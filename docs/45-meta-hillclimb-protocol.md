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
