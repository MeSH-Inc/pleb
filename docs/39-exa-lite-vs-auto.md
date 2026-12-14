# 39 — Exa `lite` vs `auto` search: paired pilot

Run on 2026-12-14 against Exa's live API with pleb `099968c` plus the `PLEB_EXA_SEARCH_TYPE`
switch. The harness is `scripts/eval/exa_ab.py`, and the queries are in
`scripts/eval/exa-ab-queries.tsv`. Raw output was written outside the repository, to
`/Volumes/rabbitx10/build/pleb-eval/exa-ab-20261214/`.

## Question

Exa bills `lite` search at $4 per 1,000 requests and `auto` at $7. Both prices cover up to 10
results with highlights. Lite searches Exa's index without fetching pages live. pleb does not
set a type, so every Exa call it makes is `auto` today. Lite accepts every field pleb sends.
The pilot tests whether lite is good enough to be pleb's default, and whether query features
can predict when auto is worth the extra cost.

## Design

- **Queries.** 240 queries, 40 in each of six kinds:
  - `exact`: error codes, errno names, exception names, file and line references
  - `conceptual`: "how" and "why" questions
  - `navigational`: requests for an official page
  - `recent`: queries with `--freshness`
  - `site`: queries with `--site`
  - `research`: long multi-part questions

  83 of the queries have a known correct page. That page was named before the run.
- **Pairing.** Each query went to both arms at the same moment. The order of the two calls
  was random (seed `20261214`), and both used `--limit 10` and the same options. Two calls
  failed, one per arm, both on the same query, with a TLS timeout.
- **Holdout.** A fifth of the queries, chosen by a hash of the query text, is the holdout.
  It is reported separately and was scored once.
- **Judging.** 105 pairs had rank-biased overlap (RBO) below 0.8, meaning their result lists
  differed. These went to blind judges in three batches, one judge per pair. Sides were
  randomized, and the judges saw only titles, URLs, snippets and dates.
- **Decision rule.** Fixed before any result was seen. Lite becomes the default for a kind
  of query when all three hold:
  - the judges prefer auto in at most 55% of decided (non-tie) pairs
  - the share of known-answer queries with the correct page in the top 5 drops by no more
    than 0.05
  - lite is no slower

## Results

All 240 queries (dev and holdout pooled):

| Measure | lite | auto |
| --- | --- | --- |
| Median latency | **418 ms** | 1,193 ms |
| 90th-percentile latency | **522 ms** | 1,886 ms |
| Known answer ranked first (83 queries) | 53 | 56 |
| Known answer in top 5 | 61 | 63 |
| Mean reciprocal rank | 0.690 | 0.719 |
| Lists with fewer than 5 results | 0 | 0 |
| Results carrying a publication date | 47% | 50% |
| Cost of this run | $0.96 | $1.68 |

Lists from the two arms largely agree: the median RBO is 0.83, and the mean overlap of the
top 5 results is 0.70.

Blind judgments on the 105 pairs whose lists differed (dev and holdout pooled):

| Kind | lite better | auto better | tie | auto share of decided pairs (95% CI) | sign test p |
| --- | --- | --- | --- | --- | --- |
| all | 24 | 17 | 64 | 0.41 (0.28–0.57) | 0.35 |
| research | 12 | 3 | 8 | 0.20 (0.07–0.45) | **0.035** |
| exact | 6 | 3 | 18 | 0.33 (0.12–0.65) | 0.51 |
| conceptual | 2 | 2 | 8 | 0.50 | 1.0 |
| recent | 2 | 2 | 9 | 0.50 | 1.0 |
| site | 2 | 3 | 10 | 0.60 | 1.0 |
| navigational | 0 | 4 | 11 | 1.00 (0.51–1.00) | 0.13 |

Known-answer results for each kind (correct page ranked first / in top 5, lite vs auto):

- exact: 9 vs 11 first, 10 vs 11 in top 5 (16 queries)
- navigational: 35 vs 34 first, 40 vs 40 in top 5 (40 queries)
- recent: 9 vs 11 first, 11 vs 12 in top 5 (27 queries)

What the judges noted:

- **Where lite won.** Mostly long research questions. Lite returned practical sources such as
  benchmarks, vendor research and current pricing pages, where auto leaned towards academic
  papers and duplicated citation records.
- **Where auto won.** Mostly short queries. Auto returned more official pages where lite
  returned mirrors or older documentation versions: the final RFC 8628 rather than drafts,
  PostgreSQL docs rather than translated mirrors, Tailwind v4 rather than v2. Every auto win
  was judged slight except two.

## Verdict

- **Overall, lite meets the rule.**
  - Auto won 41% of decided pairs, under the 55% limit.
  - The known answer reached the top 5 in 61 of 83 queries with lite and 63 with auto, a
    drop of 0.024, under the 0.05 limit.
  - Lite was 2.9 times faster at the median and costs 43% less, so the $10 monthly grant
    covers about 2,500 searches instead of 1,428.
- **By kind, the samples are too small to separate the arms**, except research, where lite
  is significantly better. Three kinds miss the rule on paper:
  - navigational: auto won all 4 decided pairs, all slight, but the known-answer results are
    equal
  - site: auto won 3 of 5 decided pairs
  - exact: the top-5 known-answer drop is one query in 16, or 0.06
- **The best routing hypothesis** is query length:
  - queries of 4 words or fewer: auto won 9 of 14 decided pairs (p ≈ 0.42)
  - longer queries: lite won 19 of 27 (p ≈ 0.05)

  This is not yet evidence. It was found after looking at the dev data, so the next run must
  test it fresh.
- **Escalation from lite to auto has nothing to trigger on.** Lite never returned a short or
  empty list, so a weak-result check would never fire.

## Limits

- **Judging.** Each pair had one model judge, and no human labels were collected to check
  the judges. The share of ties varied by batch (29, 20 and 15 of 35), which suggests the
  judges are inconsistent with each other.
- **Holdout.** 51 holdout queries is too few to report holdout results for each kind
  separately.
- **Scope.** Only Exa alone was measured. pleb uses Exa first only for `--mode semantic`,
  and otherwise merges its results with other providers under `federated`; neither setting
  was tested.
- **Live results.** Exa's index and ranking change over time, so a rerun will differ.

## Next run

1. Done: `lite` became pleb's default for Exa the same day, with `PLEB_EXA_SEARCH_TYPE=auto`
   as the way back, and the built-in Exa free-tier allowance rose from 1,428 to 2,500 requests.
2. Test the length rule on new queries: send 4 words or fewer to auto and everything else to
   lite. Weight the new queries towards short navigational and site queries.
3. Judge each pair with two judges, label 30 pairs by hand to check them, and add a run with
   `federated`.
