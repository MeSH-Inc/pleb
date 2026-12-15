# 45 — Meta-hillclimb protocol

Adopted 2026-12-15. This protocol measures whether improvements to pleb help an
agent finish a research task and whether our evaluators detect regressions.
It supplements the [corpus rules](02-swarm-hillclimb-protocol.md), the
[blind research protocol](21-swarm-research-ergonomics-protocol.md) and the
[WebMainBench gates](36-webmainbench-hillclimb-protocol.md). Those gates still
apply to their respective changes. A wave here is an evaluation milestone.
Repository iteration tiers still govern implementation.

## 1. Decision rule

Maximize **independently verified tasks completed within a fixed total budget**.
Declare one task population, one primary budget and the target failure mechanism
before proposing changes. Report the other budgets and slices alongside it.
For a question requiring several facts, credit requires the right relationships,
qualification and supporting source for every required fact. For a deliberately
unavailable source, require the correct terminal diagnosis. Report these two
populations separately so that refusing more requests cannot inflate answer quality.

Apply the following gates in order. Reject a new deterministic regression on a
protected case even if a different case improves. Require at least one improvement
on the declared objective for an efficacy change. A refactor may instead preserve
all outcomes and remove a measured cost. Do not trade a higher priority for a lower
one or combine these numbers into a weighted score.

| Priority | Measure | Acceptance |
| --- | --- | --- |
| P0 | Custody, challenge handling, citation replay, typed failures and compatibility | Retain standing tests, corpus ratchet 1.000, zero untyped error matches, zero new boundary violations and zero duplicate challenge attempts |
| P0 | Evaluator integrity | Reject every registered critical corruption, accept its correct control and require identical complete cohorts and evaluation contracts |
| P1 | Evidence and honest limitations | Zero new lost protected facts, false usable results, false absence certificates, hidden marker leaks or wrong associations of value, unit, code, caveat or source |
| P2 | Task success and transfer | Compare the same tasks at 1,200, 2,000 and 4,000 emitted tokens with shipped defaults and explicit budgets kept separate. Freeze passing cases by ID. Confirm a generalization claim on fresh independent examples |
| P3 | Cost at preserved success | Count output from all attempts divided by supported completions, actual origin requests, provider credits and p95 time to a verified answer. Report failures and timeouts separately |
| P4 | Maintenance | Report added decision sites, independent thresholds, dependency edges and measured scaling. Remove a rule when ablation preserves the higher priorities and its inverse control |

P0 and P1 are vetoes wherever the relevant tests exist. Later waves extend the
set of measured cases. Missing measurements remain unknown. P3 and P4 guide
choices after correctness. Keep noisy wall times and live results out of the
per-commit gate. Use paired repeated runs on the same hardware and report
uncertainty before claiming a speedup. If no task succeeds, cost per success is
undefined. Count failure costs in the numerator.

## 2. Evaluate the evaluator

1. Freeze the questions, allowed sources, fixtures, expected facts, negative
   controls, scorer, tokenizer, budgets and modes. Record binary revision, build
   ID, features and digest. Keep the binary under test outside shared build output.
2. Start with a supported response. Mutate one fact at a time while retaining
   plausible distractors. Swap table cells or headers, move a change to a neighboring
   release, omit a caveat or credit evidence to the wrong URL. A test must fail
   for the intended reason. Pair each corruption with a valid equivalent rendering.
3. Require unique keys and equal denominators before computing deltas. Missing,
   duplicate or extra records invalidate a comparison. A genuine timeout or
   refusal stays in the denominator as an observed outcome. Keep the original
   and candidate per-task outcomes, including wins and losses that cancel out.
4. A scorer or fixture change starts a new baseline. Run both binaries with the
   new judge. Never attribute a regrade to product code. Keep changes to the judge
   separate from product changes. For a disputed result, have an independent
   reader adjudicate the captured evidence before changing the contract.
5. Compare paired outcomes by task family, surface, language, page type and
   acquisition path. Group related templates or domains when resampling. On tiny
   panels publish counts and cases. Repeatedly tuned public tasks are regression
   tests. Use fresh blind tasks for external claims.

The offline harness measures **delivery of evidence**. A blind reader's answer
and citation review measure **task completion**. A preselected heading is an
oracle control. A focus warning is distinct from a whole-document find result.
An absence certificate applies only to the named extracted scope. A complete
acquisition can still yield an incomplete projection or a poor article selection.
Measure each transition separately.

## 3. Work sequence

### Wave 1 — Make the judge trustworthy

* Exercise the actual offline scorer with correct and corrupted responses.
  Require the WAL engine, latency column, throughput and units to stay together,
  and the changed frame limit to stay with its release. Keep raw substring hits
  visible for diagnosis. Apply the same checks on CLI and MCP.
* Add default focus calls with no byte override on both surfaces, for the original
  query and its paraphrase. Preserve the explicit-budget and preselected navigation
  controls. Charge both navigation calls. Measure emitted output before any local
  filtering and record the tokenizer. The byte estimator is diagnostic only.
* Enforce paired task identity. For WebMainBench reject partial comparisons,
  enforce the current strict loss threshold of **more than 0.10** on either F1
  or recall, and surface every newly low-recall page on dev. The 0.50 tail,
  holdout look budget and sealed vault rules in [36 §3](36-webmainbench-hillclimb-protocol.md#3-dev-holdout-and-vault)
  are unchanged. Only the assigned verifier scores a barrier.
* Exit with a reproducible offline baseline, positive and inverse tests, and
  a list of unresolved product failures. A stricter score alone earns no gain.

### Wave 2 — Find silent losses

Generate deterministic variants of existing ratchet inputs. Wrap paragraphs
individually, move navigation around sibling containers, add unrelated chrome
and repeat identical extraction. Compare protected facts, hierarchy, destinations
and code whitespace. Keep useful link lists as inverse controls. Minimize each
loss into a new frontier fixture before a production fix.

Seed cases at `764845f` include [nested ledger sheets](../tests/corpus/frontier_article_nested_sheets_kept.html)
and [a bare-body review](../tests/corpus/frontier_article_bare_body_not_hijacked_by_box_div.html).
Wrapping each paragraph in a plain div left five of nine and two of four
required substrings in article scope. Clean retained all. Also exercise linked
results and member lists across scopes. For a fixed population report coverage
(cases accepted without escalation / attempts) against risk (wrong or incomplete
evidence / accepted cases). Count both silent misses and needless escalation.

### Wave 3 — Measure the entire research task

Start from a question and a fresh state. Measure discovery → usable acquisition
→ supported passage → replayable citation → independently verified answer.
Count every tool result, help read, retry and error. Track filtered model input
separately when observable. Instrument origins to count requests. A cache-miss
flag is a proxy. Compare paid credits per verified answer separately by provider.
Use public, authorized panels outside hermetic tests and stop at active challenges.

Include ambiguous definitions, cross-section conditions, multilingual reference
docs, API changes, listings, issue threads, PDFs and datasets. Pair known targets
with unavailable sources. Measure recovery within one additional call per blocker,
including changed representations and stale digests. Test first-install time to
the first verified passage and long-running sessions separately. Track outstanding
work, children, descriptors and memory after cancellation and drain.

### Wave 4 — Optimize within the validated measures

Ablate thresholds on dev. Remove inert rules first. Vary remaining parameters
one at a time before any joint search. Protect inverse fixtures and group by host
and template. Log every attempt, including rejected candidates. Apply the original
benchmark's stop and look rules. Stop tuning and audit disagreement when proxy
gains stop transferring to independent tasks.

## 4. Wave ledger

Record the frozen inputs, base and candidate, exact commands, regressions by
case, dispositions, scorer changes, independent review and future check date.
Record unavailable measures explicitly. Keep captures local and publish sanitized
aggregates. Revisit each accepted wave three waves later.

| Measure | Denominator and interpretation |
| --- | --- |
| Mutation detection and false rejection | Rejected critical corruptions / registered corruptions and rejected valid controls / valid controls. Require 100% and 0% respectively |
| Transfer | Fresh paired gain / dev gain on the same metric when dev gain is positive. Report both deltas and uncertainty |
| Escaped regressions | Accepted changes later shown to introduce a defect / changes observed for three waves. Count distinct mechanisms too |
| Durability | Gain still present after three waves / original positive gain, replaying the frozen cohort under one judge |
| Complexity yield | Verified task gain alongside net decision sites, dependencies and thresholds. Report removals directly |
| Discovery yield | Distinct reproducible mechanisms per hour by discovery method, deduplicated across sites |

See [37](37-goodhart-risks-blind-spots-and-automated-climbing.md) for benchmark
risks and [38](38-srep08-agent-ergonomics.md) for a run where median bytes
improved while verified answers per emitted token fell.

## 5. Wave 1 record · 2026-12-15

**Decision.** Use the stricter judge for future waves. The old scorer accepted
a response with the p99 values for GroupCommit v2 and v3 swapped, scoring 7/7
hits on both responses. The [mutation suite](../bench/task_eval/test_judge.py)
now rejects **10/10** corruptions and accepts **4/4** valid controls. Seven of
the corruptions preserve every required substring. The other three substitute
the PDF origin, remove the formula condition or include a forbidden marker.
The checks cover the two declared Markdown relationships and the named controls.
Other tasks still depend on literal evidence and require independent review for
answer-quality claims.

**Reproduction.** Use [the paired commands](../bench/task_eval/README.md#paired-offline-gate)
at `5d75da6` on macOS arm64 with tiktoken 0.14.0 and `o200k_base`. Compare
like builds across revisions. The contract SHA-256 was
`4faa1c105db6a6aef715beb50b094a255d734c4084e32c29c442441a9eeb2ba8`.
Pinned binaries were copied outside the shared build tree and checked against
the build IDs derived from the source inputs. The product comparison became
available when a separate session landed `54cf1f1` during this wave. Only
`src/extract/focus.rs` changed in the product between these arms.

| Product | Build | Build ID | Binary SHA-256 |
| --- | --- | --- | --- |
| `764845f` | HTTP/1.1 release | `54fbf454e2b48bdb` | `eab5730bb8bb52684c4164a495abeea28d9f7e326f64f5ceb5e8ccdd337dfab4` |
| `54cf1f1` | HTTP/1.1 release | `44fdace30d7c592f` | `681ccfc3663f52d125b51356333ca829a009fcdb4b861639c1fb65822f74c244` |
| `764845f` | Cronet debug | `4ff1ca83cab59696` | `b6945969cbe787240de9af0636123ab1035cc559b6363800b676f90f5ffb6c22` |
| `54cf1f1` | Cronet debug | `4be5c5130795460a` | `d87c7786e4421d62b4fde385e7164fe4a4efd362a4dbe457517a138b6ff701de` |

**Evidence delivered.** Both builds and surfaces gave the following counts on
the nine answerable questions. The explicit question and navigation controls
are MCP only. Dashes mark unrequested budget combinations.

| Query and mode | 1,200 tokens | 2,000 tokens | 4,000 tokens |
| --- | ---: | ---: | ---: |
| Original, default focus | 6 → 6 | 7 → 7 | 8 → 9 |
| Paraphrase, default focus | 6 → 6 | 6 → 6 | 7 → 8 |
| Original, explicit byte cap per budget | 7 → 7 | 7 → 7 | 9 → 9 |
| Paraphrase, explicit 11,580 bytes | — | — | 7 → 8 |
| Outline then known pinned sections | — | — | 9 → 9 |

The gained case is Rust mutex recovery. The gain belongs to the parallel focus
change. The default MCP paraphrases on the release build cost 10,645 → 11,332
emitted tokens in total, or 1,521 → 1,417 per supported result including failures.
The four unavailable sources were diagnosed correctly throughout. All six
present and six absent focus controls passed per surface. No fresh blind tasks,
live acquisition, provider calls or latency comparisons were included.

**Remaining work.** The RFC 9421 paraphrase still missed the required evidence.
Focused batch remained 1/2 at 4,000 tokens. The mixed Rust workflow stayed
within budget but still lacked one of four facts. Both clean batches failed.
Keep these as separate failures. Start Wave 2 with the two paragraph-wrapper
cases above and carry forward the known linked results and member list losses.

**WebMainBench.** With `score.py compare` at `49359ca`, use retained
`rc5-hillc-dev` and `rc5-hilld2-dev` ROUGE files and pass
`--split dev --strategies pleb-article-md-renorm,pleb-article-md,pleb-clean-md --worst 1`.
All three strategies paired on 1,497 IDs. Climb F1 reproduced 0.7309 → 0.7315,
the tail stayed 120 and no recall loss exceeded 0.10. This replays earlier
extraction work. No additional holdout or vault looks were consumed.

**Verification.** The existing Buildkite qualification script now runs both
standard-library judge suites. Locally, all 22 tests passed on Python 3.9.6 and
3.14.11. Removing one row from either real report returned exit 2. Changing a
supported result to a miss returned exit 1. All four like-build comparisons
returned 0. A clean export of `5d75da6` passed formatting, Cronet all-target
Clippy with warnings denied and the Cronet suite (1,139 passed, 5 ignored,
excluding nested worker summaries). Corpus ratchet 163/163, frontier 0/2,
baseline density 0.523. This was local verification. Independent blind review,
transfer and three-wave durability remain unmeasured. Recheck at the Wave 4
barrier and keep the two product revisions separate in the ledger.

## 6. Wave 2 record · 2026-12-15

**Decision.** Keep the offline regression test. Leave runtime policy unchanged.
All 579 outputs reported complete, with no warning or truncation, yet **12 lost
protected evidence**. Every miss was in article scope (12/185). Clean (0/386)
and full (0/8) preserved the evidence on their respective inputs. Only four
pages were paired across all three scopes. The counts measure correlated
variants on selected fixtures and cannot estimate a failure rate on the web.

### What failed

| Article input | Facts retained | Affected attempts | Evidence |
| --- | ---: | ---: | --- |
| Ledger with wrapped paragraphs | 5/9 | 1 | The first four sheets disappear. [Minimal main case](../tests/corpus/frontier_article_main_wrapped_paragraphs.html) |
| Review with wrapped paragraphs | 1/4 | 1 | The real heading and two paragraphs disappear. Counting the generated title gives a misleading 2/4. [Minimal body case](../tests/corpus/frontier_article_body_wrapped_paragraphs.html) |
| [Linked results](../tests/corpus/frontier_article_linked_result_rows_kept.html) | 1/7 | 5 | The introduction survives without either results section |
| [Member list](../tests/corpus/frontier_article_member_list_beside_description.html) | 2/5 | 5 | The heading survives without the count, name or membership history |

The two wrapper losses occurred in 555 attempts derived from ratchets. The ten
others repeat two known frontier failures in 24 attempts. All four pages kept
every required fact in clean and full. Navigation before or after the body
contents and an unrelated footer caused no additional loss. Four useful lists
(directory, link-led content, linked sources and non-ASCII headings) passed
20/20 article checks. All 579 repeats agreed on content, title, outcome,
warning, truncation and UI gates.

The reduced cases distinguish two decisions in [dom.rs](../src/extract/dom.rs).
Inside a main landmark, wrapping moves direct prose into sibling containers.
`narrow_article_root` can then descend into just the dominant child. On a bare
body, `select_article_landmark_id` can count the siblings together to qualify
the largest one alone. Removing the wrappers restores both examples. Keep
these cases with the [H2 owner](36-webmainbench-hillclimb-protocol.md#9-roles-and-concurrency)
for a separate repair and promotion. No holdout or vault look was used.

### Would escalation help?

| Diagnostic acceptance rule | Coverage | Risk among accepted | Misses flagged | Needless escalations |
| --- | ---: | ---: | ---: | ---: |
| Complete | 579/579 | 12/579 (2.07%) | 0 | 0 |
| Clear (complete, no warning, no truncation) | 579/579 | 12/579 (2.07%) | 0 | 0 |
| Clear and no UI gates | 527/579 | 12/527 (2.28%) | 0 | 52 |
| Clear and, for articles, byte-identical clean output | 518/579 | 0/518 | 12 | 49 |

Rejecting every UI gate would escalate 52 good outputs while missing every
loss. Comparing scopes would require 185 extra local extractions and escalate
61 articles, of which 49 already preserved the required evidence. Use the
comparison to investigate root selection. Agreement alone cannot establish
that either projection retained the source.

### Replay and enforcement

Run `PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 ~/.local/bin/cargo test --offline --locked --features cronet --test corpus_evaluation -- --nocapture`.
The [panel](../tests/corpus_evaluation/wave2.txt) fixes 112 fixture/variant
pairs across 97 HTML files. It covers 110 successful ratchet contracts for
uncapped clean or article text and Markdown without focus, outline, section
selection or passthrough, plus the two known frontiers. Expanding the four
named cases across scopes gives 120 originals, 111 paragraph edits and 116
each of two navigation placements and a footer. Full retains chrome by design
and receives only original and paragraph checks. Repeats and comparison reads
do not inflate the denominator.

The [test](../tests/corpus_evaluation/metamorphic.rs) checks parsed wrapper
equivalence, ordered body facts, forbidden text and injected markers. For
Markdown it also compares headings, lists, link and image destinations and
literal code spans with the original in the same scope. Controls catch changed
heading depth, list nesting, reference URL, image URL and code indentation.
Only the recorded missing positions and one specific heading are allowed.
They still count as losses. Remove allowances when promoting a fix. A new
loss fails even if another page improves. A changed input fingerprint requires
a paired rebaseline under §2.

`[WAVE2]` reports counts by policy, scope and edit. `[WAVE2-CASE]` lists every
loss or escalation, and `[WAVE2-LOSS]` gives zero-based missing fact positions.
The remaining IDs passed every policy. The same judge on clean exports of
`ef3aeb1` and the parallel refactor `36bfb5d` produced identical case records
and totals. The new fixtures bring frontier to 0/4. Ratchet stayed **163/163**
and baseline density stayed 0.523. Recheck in Wave 5. Independent blind review
and transfer to fresh pages remain unmeasured.

| Local run | Build ID | SHA-256 of executable |
| --- | --- | --- |
| `ef3aeb1` Cronet corpus test | `4be5c5130795460a` | `21e60890c1ee91cf864b1bb61838af9ab7a64ef920f16ed8ba796268a5bb1972` |
| `36bfb5d` Cronet corpus test | `2b3bf9fb52bfa4ea` | `a2441cf64b49ed9d3bf4a7c278f1c864f09dc241d49cd03ff15a7d43f1bbe78b` |
| `54cf1f1` release CLI, default features | `44fdace30d7c592f` | `681ccfc3663f52d125b51356333ca829a009fcdb4b861639c1fb65822f74c244` |

The release CLI has the same product source as `ef3aeb1`. An offline
`pleb extract --json` cross-check on the generated inputs reproduced the
same 12 affected IDs, 52 UI flags and 61 article disagreements. The Rust
judge supplies the body-only counts and structural checks.

**Negative control.** In a temporary copy, replacing `Sheet one` in the
wrapped ledger's clean output produced a thirteenth loss. The test failed
on `nested_direct_paragraphs_kept/clean/paragraphs` at fact zero despite the
article allowance. Restoring the unmodified judge reproduced all case records.

**Verification.** Default-feature and Cronet corpus reports matched on
`36bfb5d`. Formatting, all-target Cronet Clippy with warnings denied and
22 Python judge tests passed. The full Cronet suite passed with
`RUST_TEST_THREADS=2` (1,142 passed, 5 ignored, excluding nested summaries).
The existing nested-utilities timing test exceeded its limit twice under
heavy host load before that run. Its threshold is unchanged.

## 7. Wave 3 record · 2026-12-15

**Decision.** Keep three measurements separate. A short research journey checks
source choice, recovery and citations. Long documents test passage selection.
A held MCP call tests whether the session can respond to cancellation. None
measures how often an unaided researcher chooses the right tool.

### Research journeys on signed RC.5

[Questions](../bench/task_eval/research/panel.py) cover utilization versus
availability, a seasonal exception, Spanish reference material, an API change,
listings, an issue discussion, a two-page PDF and changing CSV data. A script
ranks catalogue links by question overlap. It fetches the chosen page, checks
the downloaded bytes against the projection's digest, imports those bytes,
then reads the citation with blob verification. An import attests to local
bytes. It cannot establish public HTTP custody. MCP performs discovery,
acquisition and replay. Its download, read-only grant and import use the CLI.

A blind reader received the question and passage or terminal signal for each
distinct case. A different reviewer checked the [answers](../bench/task_eval/research/review.json)
against that packet. All eight answers and four abstentions were supported.
The filtered packet was 1,389 tokens. Actual model context is unknown.
The [judge](../bench/task_eval/research/score.py) credits subsequent delivery
of that same reviewed evidence, normalizing the loopback port in links. It
checks the source, receipt, replay, integrity flags, ordered operations and
request count. Five runs are repeatability checks on eight questions.

| Fresh-state arm | ≤1,200 | ≤2,000 | ≤4,000 | Tokens | Operations | Origin requests |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| CLI answers | 0/40 | 35/40 | 40/40 | 63,932 | 210 | 130 |
| MCP answers | 0/40 | 10/40 | 40/40 | 87,304 | 290 | 130 |
| CLI unavailable | 20/20 | 20/20 | 20/20 | 11,155 | 40 | 40 |
| MCP unavailable | 20/20 | 20/20 | 20/20 | 20,025 | 60 | 40 |

The [RC.6 comparison](47-rc6-integration.md) uses 2,000 tokens as its primary
budget after the pilot. Budgets filter complete traces after charging both
streams, initialization, retries and errors. CLI missed only the CSV budget.
MCP fit only the definition and Spanish cases. Its PDF cost 2,002–2,016
tokens here and crossed the boundary once in a development run. Inspect
individual runs. MCP initialization cost 243 tokens each time. Catalogue
discovery cost 435 CLI or 518 MCP tokens. At 4,000 the answerable arms cost
1,598 and 2,183 tokens per verified delivery respectively.

Both surfaces recovered the stale API digest and the changing dataset in
one additional request each, **20/20** combined. The latter required a fresh
projection pinned to the second download. The stale CSV value of 14 cm received no credit. The replay showed 17 cm. All
unavailable cases stopped after one target request, including every challenge.
The negative controls reject a duplicate challenge request, invalid receipt
binding, false verification, omitted calls, cost tampering and cohort drift.

**First use and persistence.** Three copies of the prebuilt CLI in fresh state
ran `fetch -h` before the ferry task. Median copy-to-verified-passage time
was 200 ms, including the help read (764 tokens), excluding archive download,
compilation and human reading. Warm-host p95 to verified passage across
answerable journeys was 493 ms CLI and 453 ms MCP. These timings are diagnostic.

In [one MCP session](../bench/task_eval/research/session.py), 501 ordinary
fetches and five held responses produced 506 requests. During each hold,
send cancellation and ping. **0/5 pings** returned within 500 ms. All five
cancelled calls delivered the body after release. After every drain the process
had zero unanswered IDs, zero observed children and 17 descriptors. RSS went
from 22,069,248 to 22,593,536 bytes. The samples count unanswered IDs. They cannot establish how many internal
futures survived or whether memory leaks over longer runs.

### Long-document controls

[Six known targets](../bench/task_eval/research/navigation.py) span 19,264 to
70,587 bytes, including SQLite and Rust documentation, two SDK or CLI manuals,
a protocol and a benchmark table. Each result must preserve the required
relationships, code, units and caveats. These are retrieval results. No
discovery, evidence store or new reader answers enter this denominator.

| Strategy | CLI at 1,200 / 2,000 / 4,000 | MCP at 1,200 / 2,000 / 4,000 |
| --- | --- | --- |
| Unsliced clean output | 0 / 0 / 3 | 0 / 0 / 2 |
| Natural question as focus | 6 / 6 / 6 | 5 / 6 / 6 |
| Outline then pinned sections | 3 / 3 / 3 | 1 / 3 / 3 |
| Same, then pinned find if clipped | 3 / 5 / 6 | 1 / 5 / 6 |
| Find a literal supplied in the question | 6 / 6 / 6 | 6 / 6 / 6 |
| Certify a missing literal in complete clean scope | 6 / 6 / 6 | 6 / 6 / 6 |

Each projected call has a 3,200-byte cap and links are disabled. The selector
ranks returned headings by question overlap. It picked overly broad sections
on NetPool, sync-index and Rust. A single extra literal lookup recovered all
six clipped CLI/MCP attempts, with Rust exceeding 2,000 tokens on both.
The 72 attempts used 102 origin requests. The recovery rule was tried after
seeing the misses. Test its transfer on fresh questions.

**Separate public smoke check.** Outside the gate, keyless search listed
two of three exact documentation URLs. One public capture returned
`invalid_input` and stopped. The first field script read the wrong search
result field. After correcting it, I repeated only the two successful
known-source captures. Search returned an error and stopped. SQLite and
Rust citations both replayed exactly, but neither first snippet met the
full evidence check. The two passes consumed 15 CLI results and 19,404
tokens, including the failed pilot. No paid provider was used. Public
origin counts and credits per verified answer remain unknown.

### What to climb next

1. **Protect retained evidence before more pruning.** Fix the four article
   cases from §6 with inverse controls. Probe dominant-child descent and the
   collective sibling test separately. A20 retained some earlier selections
   that were already lossy. A16's direct-text guard can be defeated by a
   wrapper. These mechanisms alone do not date the original defects.
2. **Ablate before adding thresholds.** The production portion of `dom.rs`
   grew from 5,366 nonblank, non-comment lines in RC.3 to 6,512 in RC.5.
   Start with these root decisions on dev and measure interactions, inverse
   failures and complexity removed. A numeric comparison count alone cannot
   distinguish a tunable rule from a boundary check.
3. **Keep the existing barrier rules.** [Barrier 2](35-hillclimb-record-and-sota-comparison.md)
   gained 0.0043 on holdout after 0.0052. That is one sub-0.005 wave.
   Holdout precision moved −0.0001 and recall +0.0082. Aggregate transfer
   cannot assign gains to individual commits. Defer M2/M3 tuning. A15 and
   A21 improved published F1 while losing on the climb row. Audit such
   disagreements on dev alongside the structure guards. Preserve the fixed
   split and label uncertainty on the 103-page structure panel. Open
   0.7323 / 0.6842 is still short of M1's first threshold. Follow
   [36 §8](36-webmainbench-hillclimb-protocol.md#8-targets-and-stopping) for any claim.
4. **Validate tool choice in SREP09.** Repeat the 20 matched SREP08 tasks
   with blind readers and add a separate fresh panel. Record spontaneous find
   use and verified answers per emitted token. The offline results cannot
   establish recovery of the earlier 14.4% efficiency loss. Compare Jina and
   Firecrawl on permitted public inputs separately, with provider credits
   per verified answer. Report first-attempt availability and honest challenge
   stops separately. Never retry an active challenge.

[Dev diagnostic](../bench/task_eval/research/dev_risk.py) on the retained
`rc5-sub-dev` rows uses article Markdown characters divided by clean Markdown
characters (floor denominator one). Flag ratios below each cutoff. A miss
here means renormalized recall below 0.50, a proxy for evidence loss.

| Cutoff | Accepted / 1,497 | Misses among accepted | Tail pages flagged / 120 | Other flags |
| --- | ---: | ---: | ---: | ---: |
| None | 1,497 | 120 | 0 | 0 |
| 0.25 | 1,482 | 110 | 10 | 5 |
| 0.50 | 1,421 | 91 | 29 | 47 |
| 0.75 | 1,204 | 72 | 48 | 245 |
| 0.90 | 873 | 48 | 72 | 552 |

Do not ship a cutoff from this table. It requires both projections and misses
most tail pages at 0.50. Test dropped sibling prose next. No new holdout or
vault scores were computed.

### Reproduction

Use the [RC.5 macOS arm64 archive](46-v1-rc5-qualification-report.md) at
`c98a97e`, Cronet build `358169483358401b`, executable SHA-256
`c03a1ce05c218ef8dd42bed75b78fc71c67357aea30ae6a0db8ed9c862e1c484`.
Keep the same absolute executable path and sibling installer layout across
arms. The login and shell hints include a path. Keep raw reports private.
The offline control needs only Python. For token runs use Python 3.12,
tiktoken 0.14.0 with a prewarmed `o200k_base` cache and psutil 7.2.2 for
the session probe. Collector commit `6ab24bd` produced contract
`055bc31ca38c45caa047c4fc87f7a7843bbdf4b1e562b43ba09467da24fdcfe9`.
Use `7095dd3` for the additional navigation and dev diagnostics. Set `P` to the executable, `OUT` to a private output
directory and `W` to external benchmark storage.

```sh
R=bench/task_eval/research
python3 -B -S "$R/check.py" --pleb-bin "$P"
python3 -B -S "$R/test_navigation.py"
python3 -B "$R/journey.py" --pleb-bin "$P" --repeats 5 --out "$OUT/base.json"
python3 -B "$R/score.py" "$OUT/base.json"
python3 -B "$R/session.py" --pleb-bin "$P" > "$OUT/session.json"
python3 -B "$R/navigation.py" --pleb-bin "$P" --out "$OUT/navigation.json"
python3 -B -S "$R/dev_risk.py" "$W/rc5-sub-dev/rouge_pages.jsonl"
```

For a candidate repeat the journey into `candidate.json` and run
`score.py "$OUT/candidate.json" --baseline "$OUT/base.json"` with Python.
Recheck the frozen cases in Wave 6. The delivery panel is a regression set.
