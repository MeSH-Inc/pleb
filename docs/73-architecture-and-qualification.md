# Architecture and qualification before 1.0

The review baseline is `c9f8ba8`. The released `v1.0.0-rc.17` tag points to `c64af53`. Treat them as separate upgrade inputs. This document records the requirements set before the work. The [qualification record](https://github.com/MeSH-Inc/pleb/blob/main/docs/77-architecture-qualification.md) reports the observed results and the pre-GA freeze decision. Any unmeasured required result keeps a future qualification open.

## Public commitments

- For both balanced and free-only, automatic and federated searches sharing a state directory must reserve known credits before dispatch. Concurrent CLI and MCP calls must never claim the same local credit. This is a local allowance guarantee. Provider billing and clients outside that state directory are independent.
- Unresolved spending stays reserved and is shown separately from confirmed spend. Keep it through restarts and session clear until a reliable reconciliation, the end of the applicable allowance period or an explicit correction. Release work known to be unsent or uncharged. A one-time pool does not renew automatically.
- Free-only may use unmetered providers. A metered allowance also needs a known available balance and affirmative free status from the user or reliable provider evidence. A built-in estimate, a remaining count with unknown billing status or a legacy paid=false value alone is insufficient. Some users will need to confirm --free.
- For unexplained intact files, preserve the files in place and block routine mutations only in the affected collection until explicit local recovery. Keep verified committed citations readable. Do not automatically re-publish unlisted files or expose them through MCP.
- Reopen the pre-GA 1.0 contract broadly. Reconsider CLI behavior, JSON, MCP surfaces and storage formats wherever the full program benefits. Requalify the revised contracts before freezing them again.
- Use one coordinated migration for incompatible pre-GA state. Preserve durable data, verify a private recovery copy, drain and upgrade all writers sharing the state directory, resume interrupted conversion, and retire obsolete runtime write paths. Fresh installs use the new storage directly.
- Use internal structure to improve ordinary reading, focus, search and evidence selection. Give agents on-demand access to supported relationships through CLI, JSON and MCP. Keep compact text as the normal response.
- On capture, preserve the original supported structural relationships as part of new evidence snapshots. Reproduce that interpretation after upgrades. Keep older archived projections unchanged and identify later re-extractions separately.
- Refreeze 1.0 only after all redesigned contracts and hard correctness, custody, resource, and qualification invariants have been demonstrated. Independent improvements stay in the full program. If an experiment reveals a contract defect or necessary change, resolve and retest it before the freeze.

The permanent product invariants in STABILITY.md still apply. A challenge ends acquisition immediately with a typed error, exit 2 and no second CEF request. No analytics, implicit paid probes or transmission of private evaluation data. Keep CLI and MCP outputs compact. Derive schema, help, recovery cues and profile-specific capabilities from the same decisions.

## Ownership and order

- **W0 · Qualification** can begin immediately. Missing proof prevents a pass. Deliberately broken scores, fixtures and release checks fail before any comparison counts.
- **W1 · Immediate safeguards** can begin immediately. Make each destructive path refuse uncertainty. Prove zero lost bytes, stale publications or unauthorized metered sends with isolated fixtures.
- **W2 · Authority and contracts** can begin immediately. Map each actor to allowed operations. Compile denied combinations as negative cases. Pin public schemas, private boundaries and import fixtures before conversion.
- **W3 · Search accounting** follows W1, W2. Race CLI and MCP for one available credit. Permit one dispatch. Keep an uncertain charge pending across cancellation, reset and restart.
- **W4 · Recovery and records** follows W1, W2. Interrupt each write boundary. Reopen twice and compare citations, history and usage with a reference store. Preserve unknown data.
- **W5 · Runtime limits** follows W2. Reach each ceiling in mixed workloads. Measure live workers, memory, queue time and owned resources through cancellation and shutdown.
- **W6 · Acquisition and interfaces** follows W2. Compare the requested options, bytes sent, history, saved result and final user output. Exercise each supported profile and protocol revision.
- **W7 · Document structure** follows W0, W4, W5, W6. Separate inherited cells from blanks. Verify complete row relationships, source ranges and pinned follow-ups after final response limits and offline replay.
- **W8 · Coordinated migration** follows W3, W7. Rehearse cutover from the released candidate and the audited checkout. Interrupt, resume and repeat. Preserve new spending and evidence after activation.
- **W9 · 1.0 freeze** follows W8. Account for every mandatory check on the candidate. Missing evidence keeps the freeze open. Recheck all contracts affected by a late change.

The coordinator owns shared signatures, CLI integration, migration and the final candidate. Separate fixture authors from extractors. Keep implementation slices disjoint. A change to a shared contract requires one compiling header before parallel integration. Preserve the existing test, review and subtraction requirements in [the wave protocol](02-swarm-hillclimb-protocol.md).

## Invariants at boundaries

- HTTP hop facts support a typed custody decision. Verify egress separately where public routing is required. A caller must carry its routing policy through every derived request. Authenticated acquisition must lack anonymous storage capabilities. Process diagnostics distinguish predicted from worker-confirmed behavior.
- Reserve from the most restrictive applicable allowance under a short exclusive lock. Recheck cached results, credential identity, policy and available capacity at admission. Persist the maximum local cost before a possible transmission. Never pace or do network I/O under that lock. Settle by attempt identity against its original grant, once. Keep confirmed spending, unresolved requests and disposable statistics separate. Do not discard gaps or assume an overlapping refresh covered them. Explicitly pinned and ignore routing still account for usage.
- Use a durable private write and checked directory sync for financial state. If commit is uncertain, reopen before acting. Cache and telemetry-free local diagnostics have different durability needs. Opt-in history, usage, evidence and credentials stay independently recoverable. Preserve unknown additions or reject rewrites.
- The collection manifest alone publishes membership. Under the collection lock, verify members and retain shared blobs. Record transaction intent before touching files. Clear only proven residue automatically. Local recovery previews a choice and revalidates the bytes before acting. A restored private file needs explicit authorization before any MCP exposure. Preserve old passage hashes and UTF-8 byte offsets.
- Charge expanded work at each producer. Cancellation retains worker and byte permits until the worker exits. Origin permits follow redirects. Renderer leases and daemon ownership outlive teardown. Distinguish acquisition completeness from a subsequent excerpt or wire cut. A missing literal requires a complete search of the specified representation.
- New structured evidence binds relationship origin and quote ranges to one representation, projection, scope and extractor. Preserve explicit blanks independently of inherited headers. Label inferred PDF layout. Withhold unsupported claims and provide pinned follow-ups where available.
- Rehearse migration before any live conversion. Drain writers including long-running MCP processes, verify a private backup, stage resumable changes, verify again and activate once. Old clients do not understand reservations. Never revert to an obsolete credit snapshot after new activity.

## Acceptance matrix

| ID | Wave | Required observation | Baseline source |
| --- | --- | --- | --- |
| D1 | W1 | **Retention policy**. Corrupt a 365-day policy under lock. An implicit prune refuses and retains a 100-day record. Cover true absence and an explicit cutoff. | `src/history_command.rs:202`, `src/history/storage.rs:789` |
| D2 | W1 | **First history clear**. Start a receipt before the directory exists. Clear from a second process, then finish the receipt. Only later receipts may appear. | `src/history/storage.rs:1696` |
| D3 | W1 → W4 | **Unlisted evidence**. Lose one manifest entry with matching and mismatching totals. Init, capture and delete preserve intact files. Verified members stay readable. Recovery requires a local decision. | `src/evidence/store.rs:558, 749, 1031, 1568` |
| D4 | W1 → W3 | **Explicit Exa allowance**. After the built-in estimate is saved, declare ten one-time credits. Search again and cross a month boundary. The explicit pool remains in force. | `src/search/budget.rs:176, 898` |
| D5 | W3 | **Out-of-order results**. Start with two credits. Finish the second call first, interleave a refresh and replay both outcomes. Two successful charges leave zero spendable credits. | `src/search/state.rs:537` |
| D6 | W3 | **Atomic settlement**. Interrupt each persistence step. Reopen and deliver the same outcome twice. Each possible charge is either held or recorded exactly once. | `src/search/state.rs:624`, `src/search/mod.rs:2336` |
| D7 | W1 → W3 | **Unreadable budget**. Compare absent, malformed, unreadable and future policy files. Invalid policy sends zero metered requests and stays intact. | `src/search/budget.rs:798`, `src/search/mod.rs:1405` |
| D8 | W5 | **Expanded link bytes**. Combine a long base with many relative links. Cap each URL and cumulative bytes before allocation, including navigation and deduplication. Mark omissions. | `src/extract/dom/mod.rs:226, 763`, `src/fetch/mod.rs:2539` |
| D9 | W5 | **Cancelled scans**. Cancel four active evidence scans. A fifth cannot start until a worker exits. Check cancellation between units and verify a waiting writer proceeds. | `src/mcp/session.rs:581`, `src/mcp/evidence.rs:141` |
| D10 | W5 | **Origin limits**. Mix direct, redirected, batch, crawl and evidence work in one runtime. At most two active requests reach one origin and every hop respects its learned delay. | `src/fetch/batch.rs:575`, `src/crawl.rs:1049`, `src/politeness.rs:194` |
| D11 | W5 | **Daemon shutdown**. Hold the final Cronet reference and delay teardown. Restart and clear must wait or refuse until the last owner and cleanup thread exit. | `src/daemon/server.rs:947`, `src/transport/cronet.rs:544` |
| D12 | W5 | **Renderer leases**. Race session clear against direct CEF slot creation before and after enumeration. A live lease keeps its inode and remains exclusive. | `src/context.rs:102, 171` |
| D13 | W5 | **Cold Keychain lookup**. Stall a mock credential helper. Other calls and cancellation stay responsive. Share one bounded lookup, kill and reap on timeout, then retry safely. | `src/runtime.rs:526`, `src/auth.rs:714` |
| D14 | W6 | **Negotiated capture**. Use a server whose reply depends on Accept. Match the wire request, fetched representation, history receipt and archived bytes with and without saving. | `src/main.rs:1123`, `src/evidence/ops.rs:466` |
| D15 | W6 | **Feed continuation**. Cut the feed at traversal and again at MCP serialization. Resume with the same digest and scope. Every item must appear once, or carry an explicit limit result. | `src/crawl.rs:1017, 1103`, `src/mcp/explore.rs:393` |
| D16 | W6 | **Watch page identity**. Try a real watch fixture, ordinary HTML and a script with the same marker. Preserve non-watch content. Clipped chapters cannot certify a missing literal. | `src/extract/mod.rs:1509`, `src/extract/youtube.rs:150` |
| D17 | W6 | **Setup reversal**. Round-trip project scope, core profile and public-only setup in a fake harness. Preserve user settings. A failed remove differs from confirmed absence. | `src/setup.rs:459, 953, 1915` |
| D18 | W0 | **Qualification integrity**. Omit a failed veto from the summary and remove a mandatory observation. The failure survives and missing evidence blocks a pass. Count only eligible observations. | `bench/scorecard.py:926`, `bench/eval_e3/navigation_2hop.py:285` |
| M1 | W2 | **Build identity**. Cross host and target settings. Select libraries by target. Replacing linked Cronet or embedded data changes the build ID. A test-only edit leaves it stable. | `build.rs:30, 114` |
| M2 | W2 | **PDF containment**. Contrast a capable host with a worker that reports limited, failed or unknown containment. Status and doctor distinguish prediction from actual worker evidence. | `src/doctor_command.rs:336`, `src/extract/pdf/sandbox.rs:604` |
| M3 | W2 | **Documented state access**. Trace offline extract and both crawl modes against the access matrix. Account for local stats writes and remove the stale WebMCP claim. | `src/main.rs:1932`, `SECURITY.md:45, 62` |
| M4 | W1 | **Passive CDP**. Verify passive reads skip history before any config or metadata access. Check an eligible request still records once when enabled. | `src/fetch/mod.rs:1833` |
| M5 | W1 → W4 | **Partial history scan**. Interrupt a timestamp scan midway. A later valid record must be found on retry. Never publish the full length from a partial scan. | `src/history/storage.rs:600` |
| M6 | W4 | **Mixed history versions**. Mix current and future records, including a version above 32 bits. Preserve opaque lines byte for byte. Reclaim eligible known records and report any residual cap conflict. | `src/history/storage.rs:162, 1364` |
| M7 | W4 | **Exact history replay**. Round-trip ?download, %20 and + outside redactions. Accept an exact 1,536-byte promotion input. Reject a configuration over 256 KiB before replacing it. | `src/history/redact.rs:327`, `src/history/storage.rs:878` |
| M8 | W4 | **History errors**. Parse each JSONL error as one record. Invalid --since exits 6, while a storage failure exits 1 under the proposed contract. | `src/main.rs:123`, `src/history_command.rs:116` |
| M9 | W4 | **Interrupted journal**. Append after an incomplete last line. Compact twice and confirm the next valid event survives exactly once. Preserve a valid final record missing only its newline. | `src/usage/storage.rs:118` |
| M10 | W4 | **Compaction and recovery**. Keep a ledger unavailable across many appends. Bound storage and retry work. Fail directory sync, retain pending state and replay once on recovery. | `src/usage/storage.rs:145, 343` |
| M11 | W4 | **Usage limits**. Drive daily and aggregate totals to integer limits. Both saturate. Append 201 short failures and retain only the latest 200. | `src/stats/report.rs:314`, `src/usage/storage.rs:653` |
| M12 | W3 | **Delayed monthly charge**. Start in December and settle after January spending. Preserve January totals. Attribute the late attempt to its original grant and period. | `src/search/budget.rs:193` |
| M13 | W3 | **Unresolved attempt**. Keep attempt one open through 257 later completions. Settle it twice. Debit it once. A full store blocks further admission before losing a live hold. | `src/search/state.rs:58` |
| M14 | W3 | **Incomplete balance report**. Feed partial Tavily and Firecrawl responses and out-of-range timezone offsets. Reject invented balances and arithmetic overflow. Unknown billing stays ineligible for free-only. | `src/search/budget.rs:553` |
| M15 | W4 | **Unknown evidence version**. List a collection containing a future record. Report unsupported_schema_version, retain the original and keep independently verifiable citations readable. | `src/evidence/ops.rs:1076` |
| M16 | W2 | **Credential round trip**. Use synthetic maximum escaped values. Every allowed export, including the 65,671-byte case, imports under the same bound. Oversize data fails before mutation. | `src/auth/bundle.rs:18` |
| M17 | W1 | **Page cache generation**. Interrupt a generation read or provide malformed data. A writer started before clear cannot publish, including on first use. A damaged generation never becomes zero. | `src/policy/page_cache.rs:445` |
| M18 | W5 | **Browser and HTTP cleanup**. Delay target creation beyond timeout and close only the owned tab. Split the same headers and chunk lines across packets at 64 KiB and 4 KiB. Outcomes must agree. | `src/transport/cdp/session.rs:538`, `src/transport/http1.rs:1752` |
| M19 | W6 | **RPC envelope**. Reject a wrong JSON-RPC version, Boolean IDs and IDs cancellation cannot address. Cancel string and numeric lookalikes independently. Keep notifications reply-free. | `src/mcp/session.rs:395` |
| M20 | W6 | **Recovery guidance**. Show clipped reads, focus results and next steps in plain search output. Doctor distinguishes absent, null, malformed and valid registrations. Respect declined onboarding. | `src/main.rs:1624`, `src/doctor_command.rs:144` |
| E1 | W0 → W7 | **Evidence identity**. Score the actual returned handles and their cited claims. A different edition at the same URL cannot substitute. Use offline fixtures for repeatable replay. | `bench/eval_e1/e1b_evidence_replay.py` |
| E2 | W0 → W7 | **Structural quality**. Score navigation, tracking, fragments and responsive images separately. Count errors. Swap cell pairs and test native MathML without helpful annotations. | `bench/structural/tables.py:147`, `bench/structural/dev_docs_panel.py:231` |
| E3 | W0 → W7 | **Document absence**. Compare outline and focus with equal access to literal find. Credit only a complete, matching, query-bound certified_absent result. A clipped miss earns no credit. | `bench/eval_e3/navigation_2hop.py:285` |
| E4 | W0 → W9 | **Wall classification**. Match the precise block reason. A generic blocked result cannot pass. An active challenge exits 2 with zero duplicate renderer attempts. | `bench/eval_e4/run_e4.py:548` |
| E5 | W0 → W7 | **Delivered boundaries**. Pair default and full scope on the same cases. Require a precise reason for withholding. A PDF row with swapped values must fail even if every word survives. | `bench/eval_e5/e5b_structured_boundaries.py:641` |
| E6 | W0 → W9 | **Backend provenance**. Require actual transport identity, binary provenance and the relevant OS observation. A feature flag alone leaves the Cronet claim unproved. | `bench/eval_e6/egress_check.py:455` |
| E7 | W0 → W7 | **Template retention**. Keep the Python reference separate. Run the real binary on disjoint template families with labeled retained and suppressed facts. | `bench/eval_e7/twins_and_templates.py` |
| E8 | W0 → W9 | **Veto aggregation**. Reconcile the expected cases, valid observations and each veto. For zero observed violations, reproduce 39.30% at six and 20.58% at thirteen as upper 95% bounds. | `bench/scorecard.py:926` |
| Set | W0 → W9 | **Corpus membership**. Lock promoted fixtures and tier names. Removing or relabeling a member must fail. Assert exact binary classifications. Protect the 91 files outside both fixed lists. | `tests/corpus_evaluation.rs:401` |
| Fuzz | W0 → W9 | **Reachable checks**. Reach each conditional invariant. Vary merged hop state and prior deadlines independently. Compare a reference fold and check retained facts in equivalent structured inputs. | `fuzz/fuzz_targets/fuzz_citation_and_cache.rs:54` |
| Soak | W0 → W9 | **Concurrent release checks**. Overlap CLI and MCP, correlate request IDs with actual content, gate peak and sustained growth, and confirm bad output fails even under optimized Python. | `scripts/soak-daemon-mcp.sh:194`, `scripts/test-release.sh:408` |
| Span | W5 → W7 | **Table expansion**. Charge work, cells and bytes before expansion. Exercise repeated 32 by 32 spans and sparse controls. Preserve bounded partial output without false completeness. | `src/extract/html_markdown.rs:1417` |

## Controlled studies

- **W2**. Compare visibility and narrowly scoped entry points with a small foundation crate after internal cycles are gone. Measure clean, incremental and release builds.
- **W3**. Compare bounded atomic persistence with transactional storage only for demonstrated pressure on limits or recovery. Apply identical durability and privacy checks.
- **W5**. Compare full waves versus ordered cutoff, ready queues by origin, streaming raw replies versus bounded buffers, fresh and pooled pinned HTTP/1.1 versus HTTP/2, and process-per-slot versus shared CEF.
- **W7**. Compare repeated text and structure with Markdown, equal-access outline-first and focus-first and adaptive and uniform search. Test geometry, dehyphenation, unannotated MathML, bounded YAML OpenAPI, and compact MCP guidance.

Keep held-out families and sealed data private. Use the same observations, cost constraints, warming conditions, scope and provenance in paired trials. Report correctness, coverage, latency, peak memory, failure behavior and uncertainty separately. A claim of dominance requires matched conditions. Independent studies can continue after refreeze. Any change to a required contract or hard invariant needs renewed qualification.

## Qualification

Require the protected corpus and binary classifications at 1.000, zero untyped error decisions, a clean dependency graph, both feature sets, format and Clippy, Rust 1.92, native checks, fuzz witnesses, docs and schema parity, exact wire budgets and hermetic integration tests. Include certified backend identity and target-specific evidence for all supported deployment claims. Distinguish an unavailable observation from an observed pass. Record each run against a revision and toolchain. Implementation approval does not publish a release.
