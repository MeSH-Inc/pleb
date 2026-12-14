# SREP08 · Agent research and missing evidence

14 December 2026 · [Protocol](../bench/ergonomics/srep08/README.md) · [Dossiers](../bench/ergonomics/srep08/dossiers.json) · [Measurements](../bench/ergonomics/srep08/results.json)

All 20 matched answers were grounded in both runs. The candidate also answered all four unseen questions. **The guide became 87.7% smaller in tokens, but verified answers per 10,000 emitted tokens fell 14.4%.** Two readers independently checked an absent method by processing a complete page locally. The matched check alone accounted for 43% of the candidate’s emitted tokens.

| Matched measure | Baseline | Candidate |
| --- | ---: | ---: |
| Verified tasks | 20/20 | 20/20 |
| Calls including discovery | 44 | 49 |
| Research calls, CLI + MCP | 36 + 2 | 38 + 2 |
| Invalid calls | 0 | 0 |
| Flagged repeats | 1/38 | 3/40 |
| Output over 40 KiB | 0 | 1 |
| One-step recovery | 7/8 | 8/9 |
| Observed repeat cache hits | 9/13 | 9/14 |
| Median bytes per verified task, including prorated guides | 8,666 | 5,184 |
| Raw output tokens | 45,724 | 53,439 |
| Two guide reads | 20,072 | 2,472 |
| All other output | 25,652 | 50,967 |
| Verified tasks per 10,000 emitted tokens | 4.374 | 3.743 |
| SREP08 SEI, out of 100 | 96.52 | 91.31 |

Median bytes per verified task improved 40.2%. The overall score fell 5.21 points. The largest deductions came from the full-page response (3.75 points) and three repeats (1.67 points). The recovery rate rose from 87.5% to 88.9% on a small sample of different blockers.

## What changed

- **Guide and discovery.** The bundled guide fell from 10,036 to 1,236 tokens. It recommends short known anchors or a bounded outline, then sections pinned to the acquired digest. The CLI, MCP catalog and WebFetch hook expose this choice. The catalog fits the wire limit at 9,208 bytes with the maximum request ID.
- **A useful warning.** In A2, focus selected the wrong type’s `into_inner` and flagged missing `clear_poison`. The reader fetched the outline, selected `#29` and `#31` against the same digest, and established both definitions. That cost two follow-ups. In A1 the requested word “distributing” was absent while equivalent guidance was present. A missing literal is a prompt to check the evidence.
- **Recovery.** The quotes application exposed navigation alone in Markdown. Direct, bounded HTML inspection found the embedded public data in one step. The baseline tried an unavailable renderer first. The repeat classifier charged the candidate’s successful HTML inspections in D2, E2 and I1 as friction. These calls changed the representation and produced evidence. The scores retain those penalties.
- **Cost of proving absence.** I1 cost 1,560 tokens in the baseline and 23,221 in the candidate. The baseline checked the documented method list. The candidate also checked the complete HTML via a local Python pipe, producing 22,804 tokens at the tool boundary. Removing I1 from both arms as a sensitivity check leaves 44,164 versus 30,218 tokens including guides (31.6% lower). Without guides those same 19 tasks rose from 24,092 to 27,746 tokens (15.2% higher). This is a diagnostic, and the primary result includes I1.

The candidate-only holdout used 28,846 emitted tokens across nine calls. One of two blockers resolved in a single step. J1 required a section read after two focus attempts to establish the first release. J3 independently piped a complete extracted document through a literal counter. That single response emitted 21,813 tokens. J4 successfully reused the indexed outline and digest. Both large reads used explicit high byte limits. Neither came from the default plain CLI budget.

## Controlled retrieval checks

[Replay the offline diagnostics](../bench/task_eval/README.md#retrieval-diagnostics) against both binaries. Each positive retrieval task needs every required fact and any required resource within 4,000 output tokens. The absence task needs a typed signal and the requested literal in the warning on a complete page. The paired positive requires visible evidence without a warning.

| Evidence test | Baseline | Candidate |
| --- | ---: | ---: |
| Absent literal, CLI | 0/6 | 6/6 |
| Absent literal, MCP | 0/6 | 6/6 |
| Present literal without false warning, CLI and MCP | 12/12 | 12/12 |
| Curated focus query | 9/9 | 9/9 |
| Paraphrased question | 7/9 | 7/9 |
| Outline plus preselected sections, both calls charged | 9/9 | 9/9 |

The candidate’s preselected navigation used 11,739 tokens versus 15,347 for curated focus (23.5% lower). It measures the cost when the right headings are known. Natural-language focus still missed evidence for Rust mutex recovery and HTTP signature construction. The counterfactual tests assess the tool’s diagnostic, independently of whether an agent abstains.

## Interpretation and reproducibility

The baseline was `b72386d` and the candidate was `4938753`. Both Cronet build IDs match the corresponding source revisions. The candidate also includes separate search and onboarding work in `797aa63`. Each arm used independent readers, two guided CLI assignments, one split CLI/MCP control, and an initially empty shared cache. The four J questions went to a fresh guided reader only after the candidate’s matched assignments. Workers used no provider secrets, home CEF or personal state. The local daemons stopped with no active renderers. An independent reviewer checked the captures, including both absence claims.

This is one paired run with eight research categories and four repeated control questions. Live pages, search results, cache timing and reader strategies can vary. The original SREP07 traces were unavailable. Its historical score used different dossiers and scoring rules, so it is excluded from the delta.

The corrected scorer charges all pre-pipe stdout and stderr, including help, guide reads, retries and MCP results, using `o200k_base`. Local filtering and display caps can reduce actual model input. Both full-page checks returned short summaries to the readers. The captures cannot establish billed tokens or total model context. The score weights and task set were fixed before the candidate run. In the JSON, the dimensions array follows D1 through D7 in protocol order. Task token counts exclude shared guide reads, which are recorded separately.

## Next experiments

1. Test a bounded whole-document literal check that returns the digest, checked scope, coverage, count and a few examples. Distinguish visible text, HTML and declarations. Refuse to certify absence on partial acquisitions. Include the two negative tasks and positive controls.
2. Test focus queries naming multiple definitions against duplicate names in other types. Require the requested declarations and adjacent caveats under the same byte cap.
3. Record the bytes delivered after local filtering separately from raw output. Add paired tests for productive changes of representation and blind refetches before revising the repeat rules. Re-score both arms when those rules change.
