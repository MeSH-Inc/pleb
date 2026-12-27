# Architecture qualification before 1.0

## Decision and scope

**The pre-GA 1.0 compatibility contract is frozen at `84c7280` as of 2026-12-27.** The [charter](../STABILITY.md) describes the guarantees. The [qualification receipts](qualification-84c7280.json) identify the tested builds and their inputs. Publication, a version change, distribution signing, notarization and conversion of anyone’s live data are separate operations. None is part of this decision.

The [acceptance matrix](73-architecture-and-qualification.md) starts at `c9f8ba8`. The tag `v1.0.0-rc.17` points to `c64af53`, 56 commits earlier. Both identify as rc.17. This candidate also retains that development version. Match the revision, build ID and executable digest when comparing results.

The original audit numbers 18 high-severity findings and 20 other findings. Its second heading says 25, but the additional items are unnumbered or combined. The evidence below follows the identifiers, splits the two M18 behaviors and includes the unnamed scoring, fuzz, soak, promotion and expansion checks. The audit's roadmap omitted M16 and mentioned M17 only in prose. Both have regression controls.

### Upgrade

Read the [coordinated migration guide](32-migration-0x-to-1.0.md) before running a metered search against an old state directory. Preview with `pleb session migrate --json`. An idle older MCP process can resume without understanding a hold. Drain all writers, retain a private backup and upgrade together before confirming `--writers-drained`. A fresh directory needs no migration. Never replace post-upgrade spending with the pre-upgrade backup.

### What agents and operators can rely on

- **Search.** A private ledger holds policy, grant identity, free status, accepted balance, reserved credits and confirmed spend. Automatic and federated searches sharing the directory reserve known allowances under balanced and free-only. A metered free-only request needs both an available known balance and affirmative free status. Explicit `--free` confirms billing status only. A built-in estimate alone cannot qualify. Health and statistics can be reset independently.
- **Uncertain outcomes.** A cancellation before any possible send releases its reservation. After a possible send, `pleb auth budget exa --pending` lists unresolved charges. Verify the provider outcome and use the exact ID with `--resolve ID --charged` or `--resolve ID --uncharged`. One-time grants never renew. A local ledger cannot constrain other state directories or outside clients.
- **Evidence.** The manifest determines visibility. A verified interrupted transaction can be completed locally. An unexplained intact file stays private and pauses mutations to its collection. `pleb evidence verify` diagnoses it. `pleb evidence recover COLLECTION` previews the choices. Unaffected collections and independently verified committed citations remain usable.
- **Reading.** Compact text remains the default. Use `--structure tables` for inventory or `--structure 1:3` for a row. CLI, JSON and MCP expose the same relationships on request. [Captured structure](74-structured-document-reads.md) binds the index to the source, projection, scope, extractor and quote ranges. A blank differs from an inherited value. PDF alignment is an inference. Earlier projections replay their stored bytes and report structure as `unarchived`.
- **Boundaries.** Acquisition authority follows derived requests. Anonymous custody checks precede durable publication. Worker and byte permits survive caller cancellation until the underlying work exits. A response limit can prevent a complete result. A clipped miss cannot certify absence.
- **Compatibility.** The [version 2 examples](../tests/golden/contracts-v2.json) exercise CLI, JSONL, negotiation, recovery, retry and offline replay. The schema catalog, CLI help, tool catalog and embedded reference have separate comparisons. Extractor epoch 9, archive versions and MCP protocol dates are independent of the catalog version.

## Architecture decisions

The [program](73-architecture-and-qualification.md) separated hard failures from improvements worth measuring. Results from matched small comparisons establish behavior on those fixtures. They do not establish a ranking for the web.

**Module boundaries.** Keep one distributable Cargo package. Hide the calendar implementation and guard its import path at compile time. The [paired build study](76-foundation-study.md) found a real compiler boundary for a path crate, extra packaging work, slower incremental edits in both pairs and identical stripped sizes. That leaf cannot decide the value of a larger split. Sealed acquisition contexts, explicit admission for public storage and dependency checks cover different failure modes.

**Credit persistence.** Keep one atomic private file for the authoritative ledger. A conditional database comparison would make sense if measured contention, recovery or capacity failed the required workload. The pressure exercise below measures the file design only. It gives no comparative database timings.

**Execution.** The [paired runtime studies](75-runtime-studies.md) include controls for both tight and generous budgets. Ordered crawl cutoff reduced requests from nine to two on the tight production graph, preserving order and a seven-item frontier. In the grouped 48-item batch, the second origin first saw work at a median 3.03 ms, down from 70.54 ms. Alternating inputs already reached both origins early. Total-time ranges overlapped. Keep the bounded scheduler and CPU admission for stacked decompression.

Streaming an 8 MiB reply reduced peak memory in the framing harness from 17,232 to 9,120 KiB. End-to-end publication and cancellation costs remain open. The loopback TLS control found a reuse benefit and no clear timing separation between reused HTTP/1.1 and HTTP/2 at the measured widths. A [native CEF comparison](75-runtime-studies.md#native-cef-follow-up) found lower proportional memory with one shared owner in all 24 pairs. With four active pages a shared owner failure interrupted all four. Dedicated owners preserved three and completed the warm rounds faster in every pair. Keep bounded reply admission and per-slot renderer ownership. Further pooling, streaming and protocol work needs equivalent checks for isolation, pinned destinations and late failure.

**Reading.** Retain compact text and a separately addressable relationship index. The paired tests below establish a specific information loss in the compact projection. Repeating a known header can help, but a blank in rendered text does not identify whether the source inherited a value. Preserve scope and explicit omissions where the evidence is incomplete. Report calls, bytes, tokens and processing costs separately when choosing defaults.

## Candidate evidence

The three native builds passed the [repository verification script](../.buildkite/scripts/ci-verify.sh) and the package checks. The [receipts](qualification-84c7280.json) include the full commit and tree, executable and archive SHA-256 values, toolchains, source versions and study digests. The table shows the first 16 digits of each executable SHA-256. Supplemental drivers and this report follow the candidate. They change no runtime inputs. The archive checks ran on unsigned Linux and ad hoc signed Apple Silicon packages. Repackaging, signing or changing runtime inputs requires verification of the artifacts that will actually ship.

### Source, executable and deployment checks

| Build | Build ID | Executable SHA-256 prefix | Default passed | Cronet passed | Live CEF passed |
| --- | --- | --- | --- | --- | --- |
| macOS arm64 | `33bf6f514300f0c1` | `7d29e54a49751be0` | 1,838 | 1,847 | 5 |
| Linux x86-64 | `9d73234421c32fad` | `fe8321935ac5b243` | 1,832 | 1,841 | 5 |
| Linux arm64 | `de57acc11c0b0184` | `0832133db03fd872` | 1,832 | 1,841 | 5 |
| macOS x86-64 | `589ce4a6c613746b` | `13c24ff5833fca1a` | 1,838 | Outside tier | Outside tier |

On Apple Silicon the source crate also packaged and compiled offline with its lockfile. Each native run used Rust 1.99.1 with both feature sets, plus separate Rust 1.92.0 checks. Formatting, both rustdoc and Clippy runs, the module graph, compile-fail cases, sanitizer controls, shared destination policy, dependency review, notices and the 161-package SPDX inventory passed. Each feature total counts 32 test targets. Nested subprocesses with filtered tests are excluded. Each run also exercised the two evaluation support suites (30 and four tests). The [offline contracts](../bench/contract_tests.py) ran **223 tests with no skips** under optimized Python against each newly built CLI and again against each native package.

The live CEF totals count the five opt-in tests separately. They exercise a staged sandboxed renderer with local fixtures. On Linux x86-64 they used the native host with Rust 1.99.0, which also passed 108 additional native checks. Linux package tests used the glibc 2.34 environment on each architecture. Both Linux archives had a maximum required glibc version of 2.34 and found their own adjacent `libcronet.so` after relocation. Intel Mac ran the source-only binary under Rosetta, including its Rust 1.92.0 cross-check, deployment target 14.0, versioned CLI and MCP examples, offline contracts and two migrations. This does not establish timings on Intel hardware.

The general suites leave opt-in measurements, helper subprocess entry points, live CEF and public-site checks out of their normal totals. The [public capture schema control](../tests/cli_tests/schema.rs#L2291) ran separately on Linux x86-64 and arm64 using a routed fixture between isolated network namespaces without a default route. A locally attached destination and a directly attached subnet both produced the expected private-host refusal in the initial x86-64 test. In the [offline capture check](../bench/public_capture.py), both relocated Linux packages captured one anonymous response and refused two others with the expected reasons for cookies and prohibited storage. Each collection retained only the authorized snapshot. A deliberately wrong refusal label failed on both machines. After the fixture stopped, `North`, `09:40` and `$15` replayed with verified cell citations. No live publisher or paid search provider was used to certify the contracts.

### Measurement integrity

- **Set.** All native packages measured 222/222 (1.000), with 215 [pinned files](../tests/corpus_evaluation/ratchet.txt) and seven inline cases. This protects the 91 previously unpinned files and keeps binary classifications exact. Across 559 variants per build, the [loss checks](../tests/corpus_evaluation/metamorphic.rs#L139) found zero silent losses. The [typed-error check](../tests/daemon_tests.rs#L1310) found zero untyped decisions.
- **Fuzz.** The [fixed-input witnesses](../bench/QUALIFICATION.md#fixed-input-witnesses) executed all 26 cache and citation inputs, 16 feed and sitemap inputs and 64 Markdown and data inputs. A pass required an execution record for every input. The independent fuzz workspace resolved newer dependencies. We repeated all 106 inputs from a clean source copy seeded with the application lockfile. All 156 original entries retained their version and checksum. Only the fuzz harness and three supporting crates joined the host build. Both replays agreed. The [Rust regression checks](../tests/corpus_fuzz.rs) run the semantic controls in both feature sets. Fixed replay does not measure mutation coverage.
- **Span.** The [table tests](../tests/structure_contract.rs) exercise dense repeated spans, sparse grids, omitted relationships, UTF-8 offsets, partial rows and valid follow-ups. The [independent checks](../tests/structure_contract_validation.rs) compare delivered relationships with labeled expectations. A truncated document cannot certify full-document absence.
- **Profiles.** The [negotiation check](../bench/architecture_probes.py) ran 16 sessions on each build. It crossed all four supported protocol dates with core and full discovery, with and without public-only routing. It checked request and response IDs, recovery from a 1,025-byte encoded ID, the negotiated status response, the tool inventory and a full-profile table read. A notification must not consume a reply.
- **E8.** We verified the protocol digest, candidate identity and all 20 reports and records covered by each summary, then compared the [inventory](../bench/offline_inventory.py) with each observed population. The primary manifest covers 15 studies, 22 arms and 376 cases. Adding the smoke studies and separate identity control gives 17 studies, 27 arms and 450 case observations per native package. V1 through V4 evaluated all 21, 47, 24 and four required observations respectively, with zero violations or unknowns. Every applicable hard check was accounted for. No denominator includes an excluded case.

### Resource limits and separation

The [soak](../bench/soak_daemon_mcp.py) ran for 300 seconds on each package. Every complete round required four CLI reads and one overlapping MCP session with validated content and request IDs. Peak RSS growth was limited to 65,536 KiB. Two measures of sustained growth each had a 16,384 KiB limit. One compares the last sample with the midpoint. The other compares the final two quarter medians. Descriptor growth was limited to 16. Each daemon finished with zero active work, exited, removed its socket and left no child. These measurements bound this exercise only.

| Package | CLI reads | Overlaps | RSS start / peak / end, KiB | Late change, KiB | FD start / peak / end |
| --- | --- | --- | --- | --- | --- |
| macOS arm64 | 57,212 | 14,303 | 17,168 / 18,064 / 18,064 | +0 | 19 / 19 / 19 |
| Linux x86-64 | 111,260 | 27,815 | 18,876 / 20,852 / 20,852 | +80 | 22 / 22 / 22 |
| Linux arm64 | 128,748 | 32,187 | 17,340 / 18,932 / 18,932 | +64 | 22 / 22 / 22 |

The [credit file exercise](../bench/architecture_probes.py) installed synthetic one-time grants for five providers. It compared zero, five and 2,560 held requests at one and four simultaneous writers, with 20 CLI policy updates per writer in each condition. The full case has 512 holds and 64 account slots per provider. All 300 updates per run completed with private file mode, intact accounts, grant data and holds. Resolving an exact ID charged once and retained the other holds. A full file measured 444,190 bytes against a 2 MiB read limit. The timing includes CLI startup, locking and durable replacement. It does not measure search throughput.

| Package, full ledger | 1 writer, median / p95 ms | 4 writers, median / p95 ms |
| --- | --- | --- |
| macOS arm64 | 21.76 / 23.07 | 43.12 / 46.72 |
| Linux x86-64 | 9.76 / 10.01 | 15.30 / 17.26 |
| Linux arm64 | 6.52 / 7.04 | 11.28 / 11.72 |

**Network evidence.** Each package ran the default Cronet path against a loopback response with the expected digest, one observed GET, no proxy and no daemon. Separate controls exercised HTTP/1 over a proxy and native CEF NetLog. Linux isolated network namespaces counted loopback traffic and zero other packets during the workload. They registered four deliberately blocked packets afterward for each calibration, covering TCP and UDP over IPv4 and IPv6. The Mac observer followed the fetching PID across execution. The cumulative totals matched the 665-byte request, 141-byte reply and the two UDP calibration payloads of 43 and 61 bytes.

For the separate CEF observation the six Mac renderer group PIDs agreed before and after the request. Two had entries in the OS counters. The two HTTP requests for the page and favicon accounted for 1,227 bytes out and 420 bytes in, with zero UDP payload. Linux CEF saw 24 loopback TCP packets on x86-64 and 24 on arm64, with zero other packets before calibration.

These are measurements of the specified workloads. A counter of payload bytes does not establish the absence of empty datagrams. The Mac CEF process group was measured from readiness through exit. NetLog and worker sandbox receipts are separate checks. See the [egress protocol](../bench/QUALIFICATION.md#qualify-a-relocated-cronet-package) for the Cronet observation and its limits.

### Upgrade and recovery

The [migration rehearsal](../scripts/check-migration.py) used separate builds of the published source (extractor epoch 7) and the audited source (epoch 8) for all four targets. The candidate uses epoch 9. The rehearsal verified a read-only preview, backup permissions and exact digest, accounting and history configuration preservation, immutable citation bytes and offsets, repeated activation and post-upgrade writes. An older writer could recreate its own file. It could not replace the active credit ledger. The candidate refused the contradictory state. The rehearsal also exercised a failed MCP replacement followed by a working replacement on the same pipe. The [interruption tests](../src/search/migration.rs) cover resumption at publication boundaries.

An initial Linux rehearsal copied the executable without its adjacent library, so the replacement could not start. The corrected driver stages both files and verifies their bytes. Its digest is recorded separately because it postdates the candidate. No shipping runtime, schema or example changed to pass the test.

The [cross-version diff](../bench/eval_e7/diff_stability.py) ran three comparisons for each historical source on each target. The unchanged pair and presentation-only edit produced no spurious changes. The real edit identified 4 MiB changing to 8 MiB and preserved the streaming upload exception. This checks selected upgrades, without estimating the churn of live publishers.

## What the studies establish

The [methods and commands](../bench/QUALIFICATION.md) distinguish a missed answer from a violated invariant. The counts below describe one evaluation population repeated on several builds. Repetitions, token caps and paired editions do not create independent publishers or independent readers.

| Study | Measured result | Interpretation |
|---|---|---|
| E1 | Eight of eight offline replay checks passed across editions. The fixed reader passed 21 of 24 attempts. Conflict discovery passed 25 of 26 applicable attempts with six exclusions. | The three reader misses concern the same German warranty item. Reversing source order exposed a wrong choice for key rotation. A URL alone cannot establish authority or edition. |
| E2 | Compact Markdown passed 10 of 20 composite cases. Navigation, fragment and selected-image equivalence each reached 1.0 F1. Exact href F1 was 0.854. Responsive descriptor F1 was zero. No extractor error disappeared. | The previous combined score hid both strengths and losses. A selected image URL cannot reconstruct its responsive alternatives. |
| E2 relationships | The Markdown frontier passed 13 of 14. All 20 inventories and 160 of 160 explicitly selected rows passed. Compact geometry recovered 120 of 160. | The inherited example and explicit blank collapsed to identical Markdown. Row assignments, swaps, quotes and origin are independent checks. Geometry outside the supported PDF layouts remains an inference. |
| E3 | All 29 observations passed. With equal literal access and two calls, both focus-first and outline-first verified five of five. | This panel cannot select a universal first call. A miss only counts as absence when the certificate covers the same digest, scope and literal. |
| E4 | The cold and repeated automatic runs each passed nine applicable controls. The unsigned arm passed ten. | Checks include the exact reason, exit and renderer start count. Repetition does not prove a cache hit or predict public-site rescue. |
| E5 | 45 of 46 passed. The paired boundary panel had 19 complete cases and 11 explicit withholdings. The remaining miss concerned the spelling across a PDF line break. | A retrieval join can locate the passage. Preserving the original quote also preserves the break. Literal fidelity and retrieval success are separate. |
| E6 | All 24 concealed-content and six transport observations passed. | Proxy evidence measures HTTP/1. Default Cronet and CEF require their own observations. The network observations describe their scope. |
| E7 | Nine development and nine separately scored held-out template checks passed. All three same-binary diff controls passed. | Holdout detail stays private. The Python reference is separate. The separate upgrade test covers two earlier builds. Live recapture churn remains unmeasured. |
| E8 | All 96 applicable hard observations were measured. No violation, unknown or missing control survived reconciliation. | Under independent binomial sampling, zero events in six still permits a one-sided 95% upper bound of 39.30%. At thirteen it is 20.58%. Dependent panels must stay separate. |

### Math and API references

The [math cases](../bench/structural/frontier.py) separated authored formulas from generated presentation. All six native MathML cases passed. Four lack annotations and one supplies a conflicting formula. The two generated TeX cases passed independently. Three unsupported or out-of-bounds expressions preserved the surrounding prose, warned locally and kept a negative find from certifying absence.

The [YAML controls](../bench/eval_e5/e5b_structured_boundaries.py) checked both projections of three inputs. The OpenAPI document produced the required operation heading in the default projection and exact source text in full scope. A nested lookalike and a multiple-document input stayed literal in both modes. These fixtures support the documented subset only.

### Delivery cost changes the answer

The matched study used two synthetic URL families with nine editions each. One request per edition, the same byte and token ceilings, and the actual returned digest were required. The o200k token counts below include both CLI output streams in the stated mode. Repetition supplied from source is an experimental projection. The unmodified Markdown and row replies are measured outputs.

| Delivered response | Median bytes | Median tokens | Correct at 200 B and 96 tokens | At 512 B and 128 tokens | At 2,048 B and 512 tokens | At 2,048 B and 768 tokens |
|---|---:|---:|---:|---:|---:|---:|
| Plain Markdown | 120 | 51.5 | 8/18 | 8/18 | 8/18 | 8/18 |
| Plain source-assisted repetition | 120 | 51.5 | 12/18 | 12/18 | 12/18 | 12/18 |
| Plain selected row | 257.5 | 116 | 0 fit | 18/18 | 18/18 | 18/18 |
| JSON Markdown | 359 | 131.5 | 0 fit | 2/18 (4 fit) | 8/18 | 8/18 |
| JSON selected row | 1,926 | 668.5 | 0 fit | 0 fit | 0 fit | 18/18 |

These are value scores. Only the two selected-row readers also recovered the exact relationship in all 18 cases. Blindly filling an empty cell with its predecessor scored 8/18. On the Apple Silicon package, median wall time including startup for plain Markdown and a plain selected row was 8.20 ms and 8.31 ms respectively. Maximum measured RSS was 11,072 KiB and 11,200 KiB. Timings overlapped. A projected repetition has no independently measured runtime.

Measuring just the row text would give 18/18 even at 200 bytes and 96 tokens. The full plain reply also carries recovery information. JSON includes both text and relationships. Cost these at the interface the reader actually receives. See the [budget study](../bench/structural/relationship_budgets.py) for the complete grid.

### Tool discovery

The core MCP catalog used 4,059 bytes and full used 12,212 with a 1,024-byte JSON ID and LF. The strict limits are below 4,096 and 12,288 respectively. The core guidance control improved from six to ten explicit choices out of ten. All nine executable probes passed. A count of discoverable choices cannot predict a model's accuracy.

### A word split across PDF lines

The [independent writer study](../bench/structural/pdf_breaks.py) generated 30 PDFs from ten layouts in the E5 writer, ReportLab and PyMuPDF, with matching text, font size and line positions. The words of interest appear beyond the first 128 bytes. We compared a 128-byte focus excerpt, literal find, import, offline search, citation replay and a direct UTF-8 slice of the original projection on the Apple Silicon package.

| Input | PDFs | Uninterrupted literal in projection | Target in focus | Target in archived search snippet |
|---|---:|---:|---:|---:|
| Physically split word | 12 | 3 | 12 | 12 |
| Literal spelling | 6 | 6 | 6 | 6 |
| Hyphen within one line | 6 | 0 | 0 | 0 |
| Wrapped compound | 6 | 0 | 0 | 0 |

All 30 literal checks agreed with the projection. All 30 complete projections and all 18 returned snippet citations replayed exactly. For each writer, `algo-` followed by `rithm` on a baseline 13 points lower produced the same text as `algo-rithm` on one line. The physical line break provided a retrieval hint only for the former. These three pairs share one layout. They establish a distinction that plain text loses. They do not estimate its prevalence or justify joining arbitrary hyphenated words.

### Adaptive search

Each arm had 20 trials from five scenarios, one loopback SearXNG request, two probes, two pinned reads and the same 1,600-byte projected and 8,192-byte CLI ceilings. Both produced eight verified answers, eight wrong editions and four abstentions. The adaptive allocation improved four cases and regressed four. The clustered 95% interval for the paired change in the verified fraction ran from −0.60 to +0.60. Keep the current default. The wide interval leaves adaptive allocation open.

## Audit findings and regression tests

The [original acceptance matrix](73-architecture-and-qualification.md#acceptance-matrix) maps each row to a source location in the audited revision. These observations use the candidate. The numbered links lead to 58 selected tests and fixtures for the 38 findings. Source tests, the candidate-bound Python runner and the locked fixture inventory verify different parts of the matrix. The preceding sections cover E1–E8, Set, Fuzz, Span and Soak.

| ID | Observation | Controls |
|---|---|---|
| D1 | A damaged retention policy stops implicit pruning under lock. Verified true absence and explicit cutoffs separately. | [1](../src/history/storage.rs#L2467 "implicit_prune_requires_a_readable_policy_under_lock") |
| D2 | The first clear fences a writer that began before history initialization. A new writer can still finish. | [1](../tests/history_tests.rs#L689 "first_history_clear_fences_an_env_only_writer_in_another_process") |
| D3 | An intact unlisted snapshot stays private. Other collections and verified citations remain usable. An owner can inspect, export, restore or purge the exact inspected bytes. | [1](../src/evidence/tests/recovery.rs#L56 "losing_membership_pauses_only_affected_writes_and_preserves_exact_archived_bytes") · [2](../tests/evidence_tests.rs#L371 "recovery_cli_binds_a_private_export_restore_and_purge_to_the_inspected_bytes") · [3](../src/evidence/tests/recovery.rs#L317 "interrupted_publications_converge_to_exact_manifest_on_both_sides_of_commit") |
| D4 | The one-time Exa pool replaces the saved estimate. One charge before and nine after the month boundary exhaust ten credits. | [1](../src/search/credits.rs#L1160 "ten_one_time_exa_credits_replace_a_saved_estimate_across_months") |
| D5 | Two successes spend two credits once across reversal, refresh and replay. A single available credit admits one request in both CLI and MCP role orders. | [1](../src/search/credits.rs#L1388 "later_completion_and_refresh_cannot_reopen_the_same_two_credits") · [2](../tests/search_tests/credit_race.rs#L158 "cli_and_mcp_each_win_and_honor_the_others_pending_credit") · [3](../tests/search_tests.rs#L4323 "one_credit_across_processes_and_automatic_surfaces") |
| D6 | At a publication fault, reopening sees the hold or its debit. Two replays converge on one debit. | [1](../src/search/credits.rs#L1646 "interrupt_every_settlement_boundary_reopen_and_replay_twice") · [2](../tests/search_tests.rs#L4451 "cancellation_only_releases_before_a_possible_provider_or_ipc_write") · [3](../src/search/credits.rs#L1670 "explicit_correction_needs_an_idle_provider_and_an_exact_hold") |
| D7 | Absent policy permits the control. Corruption, read denial and a future version keep their bytes and produce zero mock Exa requests, including an explicit ignore attempt against future state. | [1](../tests/search_tests.rs#L3619 "corrupt_or_unreadable_budget_config_is_never_overwritten_on_exa_settlement") |
| D8 | Raw and encoded destination limits apply to acquisition and discovery. Neighboring valid links remain. | [1](../src/extract/dom/tests/expansion.rs#L120 "raw_and_serialized_destination_caps_preserve_nearby_valid_links") |
| D9 | Four cancelled readers retain admission until exit. A queued writer can then finish. | [1](../src/mcp/session.rs#L1377 "four_cancelled_scans_keep_their_slots_until_exit_and_unblock_a_writer") |
| D10 | Direct reads, evidence capture and redirected batch work share two slots and the delay learned by crawl. A partial body retains its slot. | [1](../tests/scheduling.rs#L358 "redirects_and_direct_batch_items_share_the_delay_learned_by_crawl") · [2](../src/transport/mod.rs#L1979 "mixed_clients_share_two_slots_until_the_response_body_finishes") |
| D11 | The last native owner and the supervisor both retain the daemon lock. Teardown failure keeps storage exclusive. | [1](../src/transport/mod.rs#L1936 "daemon_lock_covers_both_final_reporting_and_cancelled_supervisors") · [2](../src/transport/cronet.rs#L1603 "daemon_storage_stays_exclusive_until_last_native_callback_and_executor_exit") · [3](../src/transport/mod.rs#L1963 "failed_native_teardown_can_finish_drain_without_unlocking_storage") |
| D12 | Clear fences first and late slot creation, preserving the inode of a live renderer lease. | [1](../src/transport/cef.rs#L1861 "clear_fences_first_and_late_slot_creation_and_keeps_live_lease_inode") |
| D13 | Cold lookups share bounded work across cancellation. A stalled helper is killed and reaped before retry. | [1](../src/runtime.rs#L685 "cold_signer_lookup_survives_cancel_shares_failure_and_retries") · [2](../src/auth.rs#L2004 "stalled_keychain_helper_is_killed_and_reaped_before_retry") |
| D14 | With content negotiation, a saved fetch and the ordinary control agree on request, response and history. Capture archives the bytes of the one request. | [1](../tests/evidence_tests.rs#L3870 "fetch_save_evidence_captures_in_one_request_and_enforces_public_custody") |
| D15 | Digest-bound feed continuation crosses traversal and wire limits without losing entries. | [1](../tests/mcp_and_cef_tests.rs#L2627 "crawl_feed_resume_survives_traversal_then_mcp_wire_cut_without_lost_entries") |
| D16 | The watch-page control and two inverses distinguish sharing a marker from being a video document. A clipped chapter tail cannot establish absence. | [1](../tests/corpus/frontier_youtube_clipped_chapter.html "frontier_youtube_clipped_chapter.html") |
| D17 | Removing project-scoped setup preserves existing settings. A failed removal differs from an absent entry. | [1](../tests/cli_tests/mcp_and_setup.rs#L3352 "setup_round_trips_project_scope_without_touching_user_settings_on_failed_remove") |
| D18 | Omitting a veto from a summary cannot hide the failure. Only valid eligible observations count. Missing hard evidence blocks a pass. | [1](../bench/test_scorecard.py#L288 "test_veto_omitted_from_summary_is_rejected_even_without_observations") · [2](../bench/test_scorecard.py#L348 "test_only_valid_eligible_observations_count_towards_bounds") · [3](../bench/test_offline_qualification.py#L275 "test_unexpected_veto_still_fails_a_quality_case") |
| M1 | Target configuration selects the linked artifact. Runtime inputs, linked bytes and embedded rules change the identity. Editing test fixtures does not. | [1](../build.rs#L231 "target_selects_linked_artifact_and_only_runtime_inputs_affect_identity") |
| M2 | Status and doctor distinguish the host prediction from a limited, failed or missing worker receipt. | [1](../tests/pdf_containment.rs#L49 "limited_worker_receipt_controls_actual_containment") · [2](../tests/pdf_containment.rs#L63 "missing_or_contradictory_evidence_never_inherits_host_prediction") |
| M3 | Offline extract and both traversal modes match the state access table, including stats writes. | [1](../tests/cli_tests/stats.rs#L472 "state_access_matches_offline_and_traversal_modes") |
| M4 | Passive attach emits no history. The same runtime records a navigation once. Linux file observation catches an injected config probe. | [1](../tests/transport_tests/cdp.rs#L1376 "passive_attach_skips_history_access_while_navigation_records_once") |
| M5 | An interrupted timestamp scan cannot publish a complete segment length. A retry sees subsequent records. | [1](../src/history/storage.rs#L2513 "partial_summary_never_publishes_full_length_and_unknown_data_survives") |
| M6 | Unknown versions survive byte-for-byte. Pruning reclaims known records first and discloses residual pressure. | [1](../src/history/storage.rs#L2551 "mixed_segments_keep_opaque_bytes_and_reclaim_known_records_first") |
| M7 | Unredacted query bytes survive replay. Promotion accepts 1,536 bytes. The configuration writer observes the 256 KiB reader limit. | [1](../src/history/storage.rs#L2617 "exact_query_identity_and_config_reader_limit_are_enforced") |
| M8 | One JSONL record distinguishes invalid arguments (exit 6) from storage failure (exit 1). | [1](../tests/history_tests.rs#L730 "history_jsonl_distinguishes_argument_and_storage_errors_in_one_record") |
| M9 | A torn journal tail and a valid record missing only LF each preserve the next event through repeated compaction. | [1](../src/usage/storage.rs#L1214 "journal_recovers_a_complete_or_torn_tail_without_eating_the_next_event") |
| M10 | Storage and retries stay bounded during unavailability. Directory sync failure leaves recoverable batches. Accepted usage replays once. | [1](../src/usage/storage.rs#L1266 "unavailable_ledger_bounds_growth_retries_and_preserves_accepted_usage") · [2](../src/usage/storage.rs#L1236 "directory_sync_failures_leave_recoverable_batches_and_never_duplicate") |
| M11 | Both credit totals saturate. The physical failure log retains at most 200 entries even for short records. | [1](../src/stats/mod.rs#L615 "daily_and_aggregate_credit_totals_saturate_identically") · [2](../src/usage/storage.rs#L1359 "physical_failure_ring_is_bounded_even_for_the_shortest_rows") |
| M12 | A December debit settled after January spending stays in its original grant and month. | [1](../src/search/credits.rs#L1295 "late_monthly_charges_settle_once_against_their_original_grant_even_after_restart") |
| M13 | An unresolved first attempt survives 257 completions. Exhausted capacity blocks new work before a live hold can be lost. | [1](../src/search/credits.rs#L1242 "a_gap_is_never_compacted_as_if_settled_and_capacity_refuses_new_work") |
| M14 | Incomplete, contradictory or unrepresentable balance data cannot establish headroom. Known amount and confirmed free status are independent. | [1](../src/search/budget.rs#L1298 "contradictory_or_incomplete_provider_reports_do_not_prove_headroom") · [2](../src/search/budget.rs#L1278 "no_invented_usage_or_unbounded_time_offsets") · [3](../src/search/credits.rs#L1791 "free_requires_two_independent_facts_and_multi_credit_requests_are_indivisible") |
| M15 | A verified future version reports unsupported schema. List and verify preserve both the unknown bytes and independently readable citations. | [1](../src/evidence/tests/version.rs#L26 "oversized_future_record_has_one_verified_version_even_after_large_extensions") |
| M16 | Maximum escaped credential bundles round-trip under the same export and import bound. Oversize input stops before mutation. | [1](../src/auth/bundle.rs#L147 "escaped_maximum_credentials_fit_the_same_export_and_import_bound") |
| M17 | An unreadable or damaged generation grants no publication authority, including after first clear. | [1](../src/policy/page_cache.rs#L2013 "damaged_generation_never_grants_a_cache_write") |
| M18 | Timed-out tab creation collects only the owned tab. HTTP header and chunk delimiter splits observe the same bounds as contiguous input. | [1](../tests/transport_tests/cdp.rs#L2858 "timed_out_cdp_create_recovers_only_the_correlated_target") · [2](../src/transport/http1.rs#L2801 "response_delimiters_observe_identical_bounds_for_every_boundary_split") |
| M19 | Bad RPC versions and unaddressable IDs cannot start or cancel work. Notifications remain silent. | [1](../tests/mcp_and_cef_tests/cancellation.rs#L612 "invalid_envelopes_cannot_start_or_cancel_work_and_notifications_stay_silent") |
| M20 | Clipped search output gives a safe next read. Doctor distinguishes absent, null, malformed and valid registrations. A declined prompt stays declined. | [1](../src/cli_output.rs#L1268 "clipped_search_read_shows_pinned_section_or_safe_offset_without_inventing_a_match") · [2](../tests/cli_tests/mcp_and_setup.rs#L3442 "doctor_distinguishes_absent_null_malformed_and_valid_registrations_read_only") · [3](../tests/cli_tests/cli.rs#L1761 "cli_auth_setup_dialog_decline_and_search_onboarding_state") |

### Follow-up on Apple Silicon

After the freeze, we found that a CEF test fixture created an unused Cronet client. It left preference files in temporary state after four of six isolated runs. [The test-only fix](../src/daemon/server.rs#L1789) uses the lazy slot allocator and verifies that retiring a worker returns the permit. No temporary state survived 32 Cronet runs or 16 default runs. Both full Mac suites and the five live renderer tests passed again with the same counts.

The rebuilt `147f897` executable kept build ID `33bf6f514300f0c1`. The Mach-O UUID and ad hoc signature changed. All 20,892,240 bytes outside those fields matched the frozen package. We repeated qualification on the new archive. All 450 case outcomes, including utility failures and exclusions, matched across the three original packages and this repeat. All 96 mandatory observations passed again. The two migration rehearsals, 16 MCP sessions, 300 ledger writes, 30 PDF cases and the table delivery comparison also agreed. The 300-second soak finished 52,652 CLI reads and 13,163 overlapping sessions. Peak RSS reached 18,080 KiB. The daemon exited cleanly. These repetitions add no independent cases to the original results.

| Artifact at `147f897` | SHA-256 |
|---|---|
| macOS arm64 archive | `2a212df07e7627c4c656b1d3d42b882dc8ab5ba3ebe40bd1e05a6cad38a7811d` |
| Relocated executable | `b64668319de906aab2d846a0b081199e100edd3a1006327868f6a57b914fbfb8` |
| Qualification summary | `ece65a803ab0854f660278ef581d44dec401dc85ea1d3b573594a2341c34a5f8` |

## How to reproduce the checks

Use an exact, clean checkout of `84c7280` with the pinned native libraries and a separate checkout containing the supplemental test drivers. Record `git rev-parse HEAD`, `git rev-parse 'HEAD^{tree}'`, `rustc -vV`, the archive checksum and the installed executable hash. Keep the source and binaries private to the test. Use a temporary state directory and disable access to user CEF and Keychain. Point `PLEB_CEF_RENDERER` at an explicitly staged renderer from the same source and set `PLEB_RUN_LIVE_CEF=1` on hosts with a native CEF runtime.

Run `bash .buildkite/scripts/ci-verify.sh --target TARGET` for each native target. Build with `bash scripts/package-release.sh --out-dir "$OUT"` and pass the archive to `bash scripts/test-release.sh`, with `--max-glibc 2.34` on Linux. Extract into a new location and set `BIN` to the absolute path of `bin/pleb`. Keep the Linux library beside it. Use a fresh output directory for each build. Run the [package protocol](../bench/QUALIFICATION.md#qualify-a-relocated-cronet-package) in the clean checkout. Verify the [fixed inputs](../bench/QUALIFICATION.md#fixed-input-witnesses) and run `~/.local/bin/cargo package --offline --locked` on the source distribution.

The following supplemental commands run from the checkout containing this record. Set `RC17` and `AUDIT` to default-feature executables built from `c64af53` and `c9f8ba8` for the same target. Neither the writer comparison nor the [matched token study](../bench/QUALIFICATION.md#compare-one-call-table-reads-with-matched-token-and-byte-limits) adds a dependency to the CLI. Their optional Python dependencies must be available locally.

```sh
python3 -B -E -S -O -m bench.contract_tests --pleb-bin "$BIN"
python3 -B -E -S -O scripts/check-contract-examples.py --pleb-bin "$BIN"
python3 -B -E -S -O scripts/check-migration.py "$RC17" "$AUDIT" "$BIN"
python3 -B -E -S -O -m bench.architecture_probes --pleb-bin "$BIN"
for old in "$RC17" "$AUDIT"; do
  python3 -B -E -S -O -m bench.eval_e7.diff_stability --pleb-bin "$BIN" --baseline-bin "$old"
done
PYTHONOPTIMIZE=1 bash scripts/soak-daemon-mcp.sh --pleb-bin "$BIN" --duration-secs 300
uv run --offline --no-project --no-config --with reportlab==4.5.1 --with pymupdf==2.3 \
  python -B -E -O -m bench.structural.pdf_breaks --pleb-bin "$BIN"
```

The [supplemental checks](../bench/QUALIFICATION.md#supplemental-architecture-checks) describe offline public capture, Linux network isolation and OS observations for the renderer. Use [the native CEF method](75-runtime-studies.md#native-cef-follow-up) for the separate process-ownership comparison. Keep restricted evaluation details off the record. Recheck any affected guarantee when a fix changes code, generated inputs, provenance or a test oracle. A clean study on different executable bytes cannot substitute for measuring the delivered package.
