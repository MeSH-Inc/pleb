# 57 — Real-page test of `claim_conflict`

Date: 2026-12-18 · Revision: `ac3f068`.

This record tests cross-source conflict flags on real page pairs, with cases written by agents that never saw the code. It is the test the freeze in `AGENTS.md` asked for. The owner then deleted the comparison (§6). File references below describe the code as it stood at `9276140`.

## 1. Method

- **Cases.** 36 pairs of real public pages (72 pages). Three agents wrote 12 pairs each, for public institutions, consumer services and technical references. They were barred from reading this repository and from using pleb. Each case has a question in the asker's own words, a label, and the statement on each page that answers the question.
- **Labels.** 15 `disagree` (same question, same scope, different answers), 9 `agree`, and 12 `different_scope` (different answers about a different region, plan, product or year). Of the 15 disagreements, 8 pair pages from two organizations and 7 pair an archived copy with the current page. 10 concern an amount, 3 a permission, 1 a requirement and 1 a date.
- **Frozen run.** The raw bytes of every page were frozen and served on loopback. `pleb fetch A B --focus Q --max-bytes CAP --json` ran on each pair at 1,600, 4,000, 8,000 (the default) and 60,000 bytes, and once more in reverse order.
- **Live run.** The same command fetched the real URLs at the default cap.
- **Isolated run.** Each pair's two labelled statements were served alone, as one-sentence pages with the same title and heading. This is the most favourable input these cases can give the matcher.
- **Judge.** A hit is a `claim_conflict` whose two spans are the labelled statements. Any flag on an `agree` or `different_scope` pair was to be read by hand.
- **Harness check.** The same harness flags a known synthetic conflict ("limited to 25 MB" against "must not exceed 10 MB") and leaves an agreeing control unflagged.

## 2. Results

No run produced a `claim_conflict`. 0 of 15 disagreements were flagged, and nothing was flagged on the other 21 pairs. With 0 of 15, the hit rate on cases like these is below 18% at 95% confidence.

Each cell gives pairs with both pages eligible for comparison · pairs with both statements in the replies · pairs flagged.

| Run | Disagree (15) | Agree (9) | Different scope (12) |
| :--- | :---: | :---: | :---: |
| Frozen, 1,600 bytes | 0 · 4 · 0 | 0 · 3 · 0 | 1 · 6 · 0 |
| Frozen, 4,000 bytes | 1 · 8 · 0 | 1 · 6 · 0 | 3 · 9 · 0 |
| Frozen, 8,000 bytes (default) | 4 · 10 · 0 | 5 · 7 · 0 | 6 · 11 · 0 |
| Frozen, 60,000 bytes | 10 · 12 · 0 | 6 · 7 · 0 | 9 · 11 · 0 |
| Live, 8,000 bytes | 4 · 10 · 0 | 5 · 7 · 0 | 6 · 11 · 0 |
| Isolated statements | 14 · 15 · 0 | 8 · 9 · 0 | 10 · 12 · 0 |

- **Order.** The reversed run matches the default row.
- **Live.** All 72 live fetches returned status 200. The live row matches the frozen row.
- **Origin.** At 60,000 bytes, 5 of 7 archived pairs and 5 of 8 two-organization pairs were eligible. None was flagged.

## 3. Why it never fires

Two conditions stop real pages before any comparison.

- **Eligibility.** A batch compares only pages whose focused reply is `ranked`, complete and not `truncated` (`src/fetch/batch.rs`). A focused reply is marked `truncated` whenever a section that matches the query is left out or excerpted ([focus.rs](../src/extract/focus.rs)). At the default cap 41 of 72 pages were eligible and both pages were eligible in 15 of 36 pairs. At 1,600 bytes 9 of 72 pages were eligible.
- **Exact keys.** Two statements are compared only when their heading path, subject and predicate are identical after a small set of rewrites (`src/extract/claims.rs`). Only paragraphs and one-line list items are read, and a sentence with a link, colon, semicolon or double quote is skipped. A quantity must be a sentence with exactly one integer, followed by a space and a unit from a fixed list (days, hours, bytes, MB, percent and similar).

The disagreements people wrote down do not have that shape:

| Disagreement | Why no key is shared |
| :--- | :--- |
| A court's claim limit changed between an archived copy and the current page; the sentence is otherwise identical | Dollar amounts, and two amounts in one sentence |
| A retailer's return window: one site says 365 days, the retailer says 60 | Different sentences and headings; "365-day" has no space before the unit |
| A function timeout changed from 900 to 1,800 seconds in a table row | Table rows are skipped; "1,800" has a separator |
| A subway fare: one site says $2.90, another $3 | Dollar amounts; different sentences |
| A parks pass: one agency says two people may sign it, another says one signature line | Different subjects and predicates |

A measurement build, with the comparison unchanged and its counts printed, shows what the matcher read:

- **It parses real pages.** At the default cap it parsed 194 statements on 27 of the 41 eligible pages, and 471 statements on 40 of 57 pages at 60,000 bytes.
- **It aligned one pair.** Two pages shared a key in a single pair, an archived and a current copy of the same court page. The five shared statements were unchanged sentences with equal values. The sentence that changed was not parsed.
- **It rarely parses the disputed statement.** In the isolated run 14 of 15 disagreements were eligible. 3 of their 28 statements parsed as a claim, and in no pair did both.

The repository's own panel (`bench/task_eval/peer_claims.py`) passed because its sentences were written in the supported shapes.

## 4. Side findings on extraction

The labelled statement was missing from pleb's full extraction on 4 of 72 pages, each in a different pair. Those pairs could not be flagged whatever the matcher did.

- **Title only.** A retailer's returns page and a city tourism page each returned only the title (43 and 56 bytes) with `content_outcome: complete` and no warning. A normal live fetch gave the same result. These were defects, and both are fixed.
  - The retailer serves its whole policy inside a `<noscript>` in an otherwise empty main landmark. Pleb dropped every `<noscript>`.
  - The tourism page wraps its body text in a container with `role="contentinfo"` inside `<main>`. Pleb dropped it as a page footer.
- **Collapsed panels.** On two government pages the statement sits in an accordion panel that carries the `hidden` attribute until a reader opens it. This is the documented default and not a defect. Pleb leaves collapsed panels out, lists each one in `ui_gates` with its label, and returns the text with `--reveal disclosures`. The first version of this section called one of the two a dropped list of unknown cause. The list is inside such a panel. The harness read only `content` and never looked at `ui_gates`.

A fifth statement was present but joined from several lines, which this harness's text match did not recognize.

### The two fixes

Both run in [repair.rs](../src/extract/dom/repair.rs), before pruning, and only inside a visible main landmark.

- A `contentinfo` role that shows at least 200 bytes and more than half of the landmark's visible text loses the role and is treated as an ordinary container. The role is still trusted at page level, on a `<footer>` element and on a smaller block inside the landmark.
- A `<noscript>` fallback replaces its element when the landmark shows under 200 bytes of other text and the fallback shows at least 200. Detection of an unrendered script shell reads the page before this step and is unchanged.

| Frozen page | Before | After |
|---|---|---|
| Retailer returns page | 43 bytes, 1 heading | 8,516 bytes, 15 headings |
| City tourism page | 56 bytes, 1 heading | 22,377 bytes, 15 headings |
| Government page, 11 collapsed panels | 4,174 bytes | 4,174 bytes (21,417 with `--reveal all`) |
| Government page, 5 collapsed panels | 2,391 bytes | 2,391 bytes (15,512 with `--reveal all`) |

Each fix has a fixture ([noscript](../tests/corpus/frontier_noscript_main_fallback.html), [footer role](../tests/corpus/frontier_contentinfo_inside_main.html)) that failed before the change, and unit tests for the cases that must stay out.

### A warning for the rest of the class

The two fixes cover two causes. Any other cause would still have returned a bare title marked `complete`. A `clean` or `article` extraction that holds no body text now carries a warning when the page has at least 200 bytes of text. The warning gives the number of bytes pruned and names `--render cef` and `--scope full` as the next steps. The outcome stays `complete`.

The warning fires on its own [fixture](../tests/corpus/frontier_no_body_text_warning.html) and on no other corpus fixture. It fires on none of the 102 frozen real pages. With one attribute edited in each of the two defective pages so that the repair no longer applies, both return the title alone and both carry the warning (11,980 and 15,291 bytes pruned).

## 5. Limits

- 36 pairs in English, collected on one day. The 18% bound is the most this sample can say about recall.
- Nothing fired, so the test says nothing about false alarms beyond none in 21 pairs.
- The authors were not told which sentence shapes the matcher supports. A set built around those shapes would score higher.
- Only the batch `fetch` path ran. Crawl and MCP call the same comparison.
- Cases, snapshots and scripts are local under the ignored `research/ablation/` directory because the snapshots are third-party pages.

## 6. Decision

On real page pairs the flag did nothing: it found no disagreement and raised no false alarm. `claim_conflict` was added after `v1.0.0-rc.8` and was never in a tagged release.

The owner decided on 2026-12-18 to delete it. The removal covers `src/fetch/claims.rs`, the statement parser in `src/extract/claims.rs`, the call sites in batch fetch and crawl, the `claim_conflict` field in CLI and MCP output and in the schema, the `peer_claims.py` panel and the conflict cases of the dated panel. Pleb no longer compares statements between sources.

Three things stay:

- The exception and scope cues that focused rendering uses, now in [exceptions.rs](../src/extract/exceptions.rs). They keep an exception with the rule it qualifies.
- Edition matching ([edition.rs](../src/extract/edition.rs)) and the `edition_conflict` outcome, which this test did not cover.
- The date cases of the dated panel, now [dated_editions.py](../bench/task_eval/dated_editions.py).

The freeze section in `AGENTS.md` ended with this decision and was removed. The two extraction defects in §4 were fixed afterwards.
