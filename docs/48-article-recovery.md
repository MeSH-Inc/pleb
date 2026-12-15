# 48 — Article recovery · Wave 4 · 2026-12-15

This is the extraction entry for [the Wave 4 plan](45-meta-hillclimb-protocol.md#what-to-climb-next)
and the [dev acceptance gate](36-webmainbench-hillclimb-protocol.md#5-acceptance-gate-for-a-climb-commit).
It covers article selection and pruning at `1d9418d`. MCP cancellation,
paired task qualification and the release decision are separate.

**Result.** [The extractor](../src/extract/dom.rs) recovered all four
frontiers. The [paired judge](../tests/corpus_evaluation/metamorphic.rs)
now rejects all twelve prior losses. Dev article F1 rose 0.0011 and
recall rose 0.0022. Five pages left the low-recall group and none entered.
Precision fell 0.0005. The short-opener and recommendation cases below
remain open.

## Frozen evidence

Before editing extraction, the offline corpus passed **163/163** ratchets
and **0/4** frontiers. All four classified correctly. Mean frontier recall
was 0.386. The Wave 2 judge reported **12/185** silent losses in article,
**0/386** in clean and **0/8** in full. These are repeated transformations
of four seeds, so the twelve outcomes are correlated.

| Loss | Protected cases | Stage responsible |
| --- | ---: | --- |
| First four ledger sheets after wrapping paragraphs | 1 | Descent counts a wrapped paragraph as nested content and can repeat the cut |
| Review title and two paragraphs after wrapping | 1 | Top-level divs together qualify a single minority block as the root |
| Linked match results | 5 | Link-led pruning removes the result panels beside longer prose |
| Member names and joining dates | 5 | Descent into the description skips its sibling list |

The two minimal wrapper fixtures test the first two mechanisms separately.
The other two fixtures are also seeds of the original, footer, paragraph
and two navigation placements. All tests use local inputs. No site rules,
URL lists, task scores or transport changes enter this comparison.

## Dev ablation

I read twelve dev cases with low article F1 and higher clean recall plus
the two linked-record losses, then examined the changed layouts. Examples
of body-level peers include repeated headed entries (`0889de67`), tables
in sibling divs (`700def25`) and sibling sections (`ca8ca4f7`) on three
different domains. `7c990955` has a description and member list under
one root. `9f41cc03` has two linked fields and a separate status field per
result. The latter two are the losses recorded in [A14 and A16](35-hillclimb-record-and-sota-comparison.md).
Each layout splits the body across sibling blocks.

I used the fixed **1,497-page dev split**. All 8,982 rebuilt rows matched
the retained RC.5 dev rows exactly, including metadata and counts.
The three calibration F1s were 0.657077 (Trafilatura), 0.648939 (Readability)
and 0.704723 (MagicHTML). No holdout or vault pages were scored or opened.

Each row below disables one condition at its original setting unless it
explicitly combines removals. The diagnostic build compared the selected
root, narrowed root and link-led detach list with each alternative, then
reran extraction for any changed decision. It rescored changed Markdown
with the original scorer and reused unchanged rows. Its default arm matched
both article scores on every page. No probe controls ship in the CLI.

Pages count changed raw article Markdown, with distinct URL hosts in
parentheses. ΔF1 and ΔR are the renormalized row, Δpub is published F1,
and in/out counts crossings of the 0.50 recall floor. The last three columns
are ratchets passed out of 163, frontiers solved out of four and losses out
of 579 under the original judge.

| Disabled at baseline | Pages (hosts) | ΔF1 | ΔR | Δpub | In/out | Ratchet | Solved | Lost |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Article minimum 100 B | 4 (4) | +0.000237 | +0.000349 | +0.000228 | 1/2 | 163 | 0 | 12 |
| Lone article share 25% | 18 (18) | -0.002845 | -0.004645 | -0.002559 | 10/0 | 162 | 0 | 17 |
| Multiple article share 65% | 39 (36) | -0.007165 | -0.012880 | -0.006924 | 28/1 | 162 | 0 | 17 |
| Main landmark minimum 100 B | 6 (6) | -0.001404 | -0.001781 | -0.001282 | 4/0 | 163 | 0 | 12 |
| Fallback minimum 150 B | 2 (2) | +0.000014 | -0.000044 | +0.000007 | 0/0 | 163 | 0 | 12 |
| Fallback majority (accept any qualifying block) | 21 (20) | -0.005954 | -0.008729 | -0.005202 | 17/0 | 161 | 0 | 21 |
| Collective majority (individual only) | 17 (17) | -0.000779 | +0.002618 | -0.000801 | 1/6 | 163 | 1 | 11 |
| Descent minimum 600 B | 77 (76) | +0.001140 | -0.002849 | +0.000896 | 6/0 | 163 | 0 | 12 |
| Dominant share 80% | 299 (284) | -0.029669 | -0.073644 | -0.026483 | 140/0 | 163 | 0 | 12 |
| Direct prose stop 5% | 60 (59) | +0.000423 | -0.002398 | +0.000409 | 3/0 | 162 | 0 | 16 |
| All descent | 765 (720) | -0.012573 | +0.013693 | -0.012324 | 0/12 | 162 | 2 | 11 |
| Collective majority + descent | 779 (733) | -0.013303 | +0.016301 | -0.013075 | 1/18 | 162 | 3 | 10 |
| Descent + link-led pruning | 903 (849) | -0.017672 | +0.014997 | -0.017238 | 0/13 | 161 | 3 | 11 |
| Div/section fallback + descent + link-led pruning | 1124 (1041) | -0.030407 | +0.024454 | -0.029658 | 2/33 | 160 | 4 | 15 |
| All link-led pruning | 226 (218) | -0.001760 | +0.001120 | -0.001691 | 0/0 | 162 | 1 | 12 |
| Running prose floor 300 B | 115 (111) | +0.000867 | +0.000012 | +0.000825 | 0/0 | 163 | 0 | 13 |
| Running prose multiple 2× | 35 (34) | +0.001053 | -0.000575 | +0.001022 | 1/0 | 163 | 0 | 12 |
| At least two links | 246 (231) | +0.000617 | -0.000368 | +0.000565 | 0/0 | 163 | 0 | 12 |
| Link-text share 50% | 252 (240) | +0.001378 | -0.002095 | +0.001192 | 1/0 | 163 | 0 | 12 |
| Comma exception (10) | 1 (1) | +0.000038 | ≈0 | +0.000033 | 0/0 | 163 | 0 | 12 |
| List exception (50%) | 115 (110) | +0.001548 | -0.000533 | +0.001403 | 1/0 | 163 | 0 | 12 |

No tested predicate was inert. Deleting the direct-prose stop raised
mean F1 but lost the ledger, introduced three tail pages and increased
paired losses to 16. Removing the 300-byte running-prose floor raised both
mean F1 and recall yet broke Markdown structure on the wrapped
`ratchet_clean_docs` input. Removing link-led pruning swapped five result
losses for five teaser leaks. It left the aggregate at twelve.

Turning off all three stages solved the four frontiers while **breaking
three existing ratchets** (article body, subscription promo and trailing
teasers) and losing 15 variants. The two-way descent plus pruning removal
cost 0.017672 F1, worse than the sum of separate losses (0.014333).
No existing numeric threshold was tuned or removed. These are diagnostic interventions,
not 21 candidate submissions or evidence of transfer.

## Two dev attempts

**Attempt 1 rejected.** Treating every single-paragraph div as direct text
and protecting any headed container with a mixed-text list admitted unrelated
sidebars. On the original judge this solved 4/4 with 163/163 intact and
zero panel losses. Dev climb F1 fell 0.0010 (95% CI −0.0023 to +0.0004),
published F1 fell 0.0010 and clean was flat. Recall rose 0.0027, tail
120 → 115 with no entrants. Six pages gained over 0.10 F1 and fourteen
lost over 0.10. That fails conditions 3, 6 and 7. No page lost over 0.10
recall. These are all required reviews on the climb row. I compared both
outputs with the reference. Every original nonblank Markdown line remained
present on each of the fourteen pages.

| Dev IDs | Added material | Verdict |
| --- | --- | --- |
| `03a58f29`, `97e491aa` | Search, shipping and site navigation | Addition |
| `cff70593`, `35b334ac`, `c1a92723` | Featured stories, photographer panel and photo links | Addition |
| `850d3310`, `5712b969`, `7a120abf` | Profile, notification and subscription widgets | Addition |
| `ecf96c8c`, `989f1d86`, `451659f5` | Store heading, byline and breadcrumbs | Addition |
| `4a408b72`, `c4171912`, `ab46da85` | Print tools, comments and contents links | Addition |

**Attempt 2.** A sole wrapped paragraph can still win. Other wrapped
paragraphs count toward the existing direct-prose stop. Sibling wrappers
prevent one paragraph from claiming the body during fallback selection.
Only layout divs contribute to the collective fallback score. Sections,
single paragraphs, unlinked headed entries and direct table wrappers no
longer contribute to that sum. Any individual majority can still qualify
subject to the sibling-wrapper check.

A list needs a direct heading before the list or its containing block and
repeated entries with linked names and separate text fields. Result panels
need repeated div rows with a separate plain field and multiple linked
fields. The same field check supports both decisions. Inverse tests cover
navigation, a plain menu, dated feed links, and teasers with reading times.
Tests also exercise peer sections, headed entries and table wrappers.

**Attempt 2 passed the regular climb gate.** This repairs the root and
pruning decisions in `1a3d497`, `4b624a7`, `8acf997` and `eb96eee`.
No waiver, discount, relaxed repair criterion or holdout look was used.

| Dev metric | Base F1 | New F1 | Paired ΔF1, 95% CI | Δprecision | Δrecall | Recall <0.50 |
| --- | ---: | ---: | --- | ---: | ---: | ---: |
| Article, renormalized | 0.731480 | 0.732578 | +0.001098 [+0.0003, +0.0023] | −0.000484 | +0.002221 | 120 → 115 |
| Article, published | 0.684781 | 0.685798 | +0.001017 [+0.0002, +0.0021] | −0.000460 | +0.002081 | 173 → 169 |
| Clean | 0.643147 | 0.643147 | 0 [0, 0] | 0 | 0 | 132 → 132 |

All 8,982 rows matched a second comparison that re-scored only changed
article Markdown. Each calibration row and clean score stayed identical
page by page. The 15 changes were distributed over 15 hosts and 15
distinct opening-tag patterns. Resampling whole groups 2,000 times
(seed 0, page-weighted mean) gave climb ΔF1 intervals of +0.00023 to
+0.00222 for 1,353 URL hosts and +0.00027 to +0.00230 for 1,396 patterns.
A pattern here is the first 32 opening tag names after the body tag, or
from the start of the document if absent. It is a proxy for a template.

There were six gains and zero losses above 0.10 F1. No page lost more
than 0.10 recall, entered the tail or required a discount. The five tail
exits were `0889de67`, `5e8a746e`, `6bd2a421`, `becffeda` and `ca8ca4f7`.
The climb and published F1 changes have the same sign on every moving page.

**What remains.** I checked all 15 changed outputs. Four had small
F1 losses. These were additions on `e3e2d8c4` (bulletin and rights
footer), `76b34773` (publication metadata), `7947b15e` (issue and posting
details) and `0041e2a5` (nearby accommodation recommendations). The largest
F1 decline was 0.05012 on `e3e2d8c4`, also the only recall decline (0.00180).
All four retained each previous nonblank Markdown line. Across the other
eleven outputs the only missing line was a synthesized site-suffixed title
on `5e8a746e`. Its replacement was the reference H1.

The result rows on `9f41cc03` raised recall from 0.6870 to 0.8097.
Names and joining dates on `7c990955` raised recall from 0.2799 to
**0.4061**, still below 0.50. Removing all link-led pruning gained more
recall on the former (+0.154 vs +0.123) but broke the teaser control.
The minimal fixtures cover the protected facts, not every reference token.

On a separate synthetic probe, a 34-byte opening paragraph wrapped in a div
beside 1,204 bytes of prose was still lost under both body and main. Its
share falls below the existing direct-prose stop. At 68 and 136 bytes
both layouts recovered the opener, which the baseline lost. Keep the short
opener and recommendations as follow-up cases. No further tuning on dev.

**Maintenance.** Production `dom.rs` went from 6,512 to 6,595 nonblank,
non-comment lines before the test module (+83, ceiling 120). Lexical counts
of `if`, `while` and `match` rose by 15, and `&&` and `||` by 15. These are
source counts, not independent decisions. Repetition requires two rows,
and a div result row requires two linked fields plus a plain-text field.
No new byte, ratio or host thresholds or dependencies. Descent no longer
allocates a candidate vector at each level.

A synthetic scaling check used equal numbers of wrapped paragraphs and
linked list items, one warm-up and eleven alternating CLI runs per binary
on a shared host. This includes process startup. Median elapsed milliseconds
for baseline → candidate were 13.62 → 13.45 at 128 pairs, 16.16 → 14.56 at
512 and 38.19 → 45.29 at 2,048. The largest input ran slower in this sample.
This is a diagnostic under concurrent load. No speed improvement is claimed.

## Paired promotion check

The product (`03f751f`) and promotion (`bb2948b`) are separate changes. The original judge ran
before any fixture change. Of 579 paired outcomes, exactly twelve changed
from lost to preserved. All were article cases in the four families above.
None of the previous 567 successes regressed. Neither a clean case nor a
full case changed verdict. All 579 still reported complete. The optional
article/clean equality diagnostic accepted 529 instead of 518, leaving 50
unnecessary escalations. It still needs a second extraction for each article.

The new judge removes all four allowances including the wrapped review's
real H1 exception. The only fixture edits are the four tier fields. Two
are inputs to the frozen panel, so the raw-input fingerprint necessarily
changes. The HTML, protected strings, expected order, panel IDs and
transformations are byte-identical.

| Product | Original tiers and judge | Promoted tiers and strict judge |
| --- | --- | --- |
| `1d9418d` | 163/163, 0/4 frontier, 12 lost | 163/167, the same 12 lost, test fails |
| Attempt 2 | 163/163, 4/4 frontier, 0 lost | 167/167, no frontier left, 0 lost |

Original input SHA-256 `78f3729e5b7275e95a951d7ace33507b51ee634b7a74a7c154f96a38395535de`.
Promoted input SHA-256 `560e4f14ce1ffb061a5a04e83afaf1f23f9514292904fd98f5d3f104c0057263`.

## Verification

Formatting and all-target Cronet Clippy with warnings denied passed.
The isolated Cronet suite passed before and after promotion with 1,149
tests, five ignored and zero failures, excluding nested test summaries.
This includes the zero-untyped-error assertion. The promoted ratchet
score was **167/167** and baseline signal density stayed at 0.523.

The base and candidates were built from clean source exports. Temporary
candidate commits used a private index. The accepted product and inverse
tests in `03f751f` match the second scored export byte for byte. Release
executables used default features. The full Rust tests included Cronet.

| Export | SHA-256 of release CLI |
| --- | --- |
| Base `1d9418d` | `237eb4919e1a9abdb920be51bbda3236672ecd098c3b7a2dc9ef12fa35dec501` |
| Rejected local candidate `2bce603` | `88acae1a8ed84a05cfc05adf93f8cfa4dd59a1222397a7a025a78322b9283683` |
| Accepted local candidate `14b7df8` | `7d29d3e948c3b9e83077876d85b49ff874a205a10e044ffa96b023aa23ece86c` |

The local scorer SHA-256 was `d9ec988a2709248dd5e8ecda90dbf48e670a44b534a36f0ff59b2f2d28706bdc`.
The retained RC.5 dev score file SHA-256 was
`5ba5423e46e97ae45fb3918b1fe04019a7c4b7c61ffd36d16c6809f4af73cfdc`.
A cached test executable from a different export initially reported the
promoted fingerprint during inverse diagnostics. I discarded those results,
forced a rebuild and checked the original fingerprint on all 22 arms
including the default. The diagnostic builds are outside the repository.

## Reproduction and follow-up

Start from a clean export for each revision. Use the same locked dependencies
and local Cronet archive, a private external build directory, short temporary
state directories and `PLEB_NO_HOME_CEF=1`. Run the tests against both
product revisions with each version of the judge. Check the input digest
before comparing the per-case logs. An omitted case passed every policy.

```sh
CARGO="$HOME/.local/bin/cargo"
"$CARGO" test --offline --locked --test corpus_evaluation -- --nocapture
"$CARGO" fmt --check
"$CARGO" clippy --offline --locked --all-targets --features cronet -- -D warnings
RUST_TEST_THREADS=3 "$CARGO" test --offline --locked --features cronet
"$CARGO" build --offline --locked --release --bin pleb
```

Use [the existing scorer](../bench/webmainbench/score.py) with the pinned
MinerU checkout. The local runner called its `_rouge_items`, `_init` and
`_rouge_worker` with six workers and a private `/tmp/pleb-t-<pid>-0` directory
(mode 0700). Equivalent scorer options for each clean release binary and
the paired comparison follow. Use the same strategy order for the seeded
bootstrap.

```sh
S=bench/webmainbench/score.py
ROWS=pleb-article-md-renorm,pleb-article-md,pleb-clean-md,trafilatura-html-md,readability-html-md,magichtml-html-md
"$PYTHON" "$S" rouge --bench "$BENCH" --mineru-html "$MINERU" \
  --pleb-bin "$BIN" --out "$OUT" --split dev --jobs 6 --strategies "$ROWS"
"$PYTHON" "$S" compare "$BASE/rouge_pages.jsonl" "$OUT/rouge_pages.jsonl" \
  --split dev --strategies "$ROWS" --worst 3
```

To repeat an ablation from `1d9418d`, omit just the named predicate in
`select_article_landmark_id`, `narrow_article_root`, `link_led_block`,
`link_led_block_is_content` or `collect_article_link_led_prune_ids`. For
a disabled stage, return the incoming root or skip only the named detach
pass. Rebuild and run the same corpus and dev commands. Compare raw article
Markdown with links and images suppressed per the scorer. Keep clean and
the calibration extractors as fixed controls. Do not use ablation scores
for the acceptance comparison.

Recheck the original panel and these inverse tests in Wave 7. The independent
barrier verifier owns holdout, the full structure comparison and transfer.
No external task-success or milestone claim follows from this run.
