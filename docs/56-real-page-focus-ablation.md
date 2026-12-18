# 56 — Real-page focus ablation and ranking repair

Date: 2026-12-18 · Revisions: `982859d` (rc.8), `aa9f2c8`, `6fcc78f`, and the repair that lands with this record.

This record tests the post-rc.8 answer-matching work against questions and pages that its authors never saw. It is the ablation named in the freeze section of [AGENTS.md](../AGENTS.md). The owner then removed the question lexicon and the `focus_support` verdict (§5).

## 1. Method

- **Pages.** 30 real public pages, frozen as raw bytes: 10 institutional policies (libraries, universities, municipal services, transit, parks), 10 consumer and government rule pages (travel, retail, government, finance, software terms) and 10 technical references (API limits, standard libraries, CLI manuals, specifications, configuration). Extracted text is 8 to 83 KB per page, median 14 KB.
- **Questions.** 3 answerable and 1 unanswerable question per page, written by three agents that were barred from reading this repository. Each question is in the asker's own words. Each answerable question carries 1 to 3 exact gold spans of 2 to 10 words. All 113 spans occur in the full extraction of both rc.8 and `6fcc78f`, so no question was dropped.
- **Judge.** `pleb extract --url U --focus Q --max-bytes CAP --json` runs offline on the frozen bytes. A hit means every gold span is in the returned passage. Caps are 800, 1,600, 4,000 and 8,000 bytes.
- **Arms.** rc.8, `6fcc78f`, and `6fcc78f` with `vocabulary::Request::new` returning `None` (the question lexicon off). Checkpoint builds locate changes. All arms use the release profile without LTO.

## 2. Results

Hits out of 90 answerable questions.

| Build | 800 | 1,600 | 4,000 | 8,000 |
| :--- | ---: | ---: | ---: | ---: |
| rc.8 `982859d` | 45 | 61 | 82 | 84 |
| `13ffbb9` (parent of `aa9f2c8`) | 45 | 61 | 82 | 84 |
| `aa9f2c8` | 33 | 46 | 76 | 82 |
| `6fcc78f`, lexicon off | 33 | 47 | 74 | 82 |
| `6fcc78f` | 33 | 47 | 74 | 82 |
| Repair | 45 | 62 | 81 | 86 |

- **The lexicon changed no outcome.** With it off, the reply text differed on 2, 1, 2 and 2 of 120 questions at the four caps and no hit changed. 36 of the 120 questions open with "how many", "how much" or "how long".
- **`focus_support` was absent from all 480 replies.** It also stayed absent for "How long can I borrow a book?" on both library pages.
- **Unanswerable questions were not distinguished.** All 30 returned `focus_outcome: ranked` with a passage.
- **`6fcc78f` delivered fewer answers than rc.8 at small caps.** Paired by question: 14 lost and 2 gained at 800 bytes (exact two-sided p = 0.004), 19 and 5 at 1,600 (p = 0.007), 12 and 4 at 4,000 (p = 0.08), 6 and 4 at 8,000.
- **`aa9f2c8` accounts for the whole drop.** The 15 later commits that touch focus, claims or editions net +1 at 1,600 bytes and −2 at 4,000.

## 3. Cause and repair

`aa9f2c8` ranks sections by BM25 divided by `sqrt(1 + bytes / 256)` when a query has more than one term. For a query without a question mark the strongest BM25 section is exempt and stays first. For a question it was not. A long section is delivered as an excerpt, so its whole size overstates its cost, and BM25 already normalizes for length. On real pages a short introduction that shares a few words with the question outranked the long section that holds the answer, then consumed the budget.

The repair keeps the strongest BM25 section first for questions too. Only a requested formal grammar may still lead. Cost ranking continues to order the remaining sections.

- **Fixture.** [frontier_focus_strongest_section_first.html](../tests/corpus/frontier_focus_strongest_section_first.html) is a sanitized analog of one failing page. It failed at 1,200 and 1,600 bytes before the change with the ratchet at 200/200, and passes after it at 201/201. Its `compact_answer` variant is the inverse control. The cost fixtures from `aa9f2c8` still pass. Reverting to plain BM25 order fails three of them.
- **Selection.** Five candidate changes were scored on the consumer panel only. The other two panels were scored once, after the choice.
- **Existing gates.** `cargo test --features cronet` passes. The [paired offline gate](../bench/task_eval/README.md#paired-offline-gate) between `6fcc78f` and the repair reports no gained, lost or newly violating case in 42 groups. Those panels did not register the drop or the repair.
- **A gate that was not run.** [focus_budgets.py](../bench/task_eval/focus_budgets.py) was not part of that check. The build just before the repair passes 180 of 180. The repair passes 174. One natural-language question on the synthetic API page loses its three required statements at 3,200, 4,000 and 5,000 bytes, on the CLI and over MCP. rc.8 fails the same six checks among 40. The `url` row of [journeys.py](../bench/task_eval/journeys.py) fails for that question too, so that panel exits 1. The lexicon removal and the `claim_conflict` deletion did not change these results. Found on 2026-12-18 after the repair landed.
- **Its cause and fix.** The question names the release as `2.4` and the page labels its section `v2.4`. The two were unrelated terms, so the answer section matched two of eleven query terms and a long neighbouring section led and filled the reply. A bare dotted number in a query now also matches its `v` label ([frontier_focus_bare_version_label.html](../tests/corpus/frontier_focus_bare_version_label.html) holds the case and a control for another version). `focus_budgets.py` is back to 180 of 180 and `journeys.py` passes. On the 90 real questions no reply changed at any of eight caps from 800 to 8,000 bytes, so this is no evidence of a real-page gain.
- **An alternative that was measured and dropped.** Holding back up to a third of the reply for other sections scoring at least half the leader also fixed the case. On the real questions across the same eight caps it lost four answers and gained one.

| Panel | Build | 800 | 1,600 | 4,000 | 8,000 |
| :--- | :--- | ---: | ---: | ---: | ---: |
| Consumer (30, used to choose) | rc.8 | 15 | 21 | 26 | 27 |
| | `6fcc78f` | 11 | 17 | 24 | 26 |
| | Repair | 15 | 22 | 27 | 28 |
| Institutional and technical (60, held back) | rc.8 | 30 | 40 | 56 | 57 |
| | `6fcc78f` | 22 | 30 | 50 | 56 |
| | Repair | 30 | 40 | 54 | 58 |

## 4. Limits

- One panel in English. Pages are short enough that the 8,000-byte cap covers most of them.
- The judge measures delivered passages. No model answered the questions.
- Natural questions only. Keyword focus queries, which `--focus` help recommends, are not covered.
- `claim_conflict` and edition handling across two sources were not tested. That needs page pairs.
- The panel is no longer blind for focus ranking. Use a new one for the next claim.
- The panel, snapshots and scripts are local under the ignored `research/ablation/` directory because the snapshots are third-party pages. Rebuild a panel from the method above to repeat the test.

## 5. Decision

The owner decided on 2026-12-18 to remove the question lexicon and the `focus_support` verdict, since neither changed a real-page outcome. The removal reverts `c2a9ec2`, `49caccf`, `30de3f8` and `6fcc78f`: `src/extract/focus/vocabulary.rs` and its `context` module, `src/extract/claims/support.rs`, the `focus_support` output field, five corpus fixtures and four `bench/task_eval` panels (`vocabulary.py`, `phrasing.py`, `sufficiency.py`, `context_questions.py`). `focus_support` was never in a tagged release. The ranking repair in §3 stays.

After the removal the panel scores 45, 62, 81 and 86, the same as the repair alone.

Cross-source conflict flags (`claim_conflict`) were tested on real page pairs and then deleted the same day. See [57](57-real-page-claim-conflict-test.md).
