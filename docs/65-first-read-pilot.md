# 65 — First-read pilot: rc.11 against rc.12

Date: 2026-12-21 · Tests steps A and B of [docs/63](63-first-read-answers.md), then [step E](#step-e-result) · Development tasks only. The 40 held-back tasks were not written or used.

**Result.** rc.12 did not reduce repeat reads. Agents use repeated `--find` when they have read the bundled skill, and never otherwise. In real sessions they have almost never read it. In the pilot the repeats come from pleb's default 32 KB cut, which steps A and B do not change. The [field check](#field-check) found that this does not hold for real sessions, where the cut hid matches instead.

## Setup

- 20 tasks on 20 sites, written by two agents that did not know what was being tested: 10 shop and government pages, 5 documentation and registry pages, 2 PDFs, and 3 URLs that return a 404, a bot check or a sign-in page. Four pages are not in English. Three questions have no answer on the page.
- 17 pages were frozen and served from pleb's page cache under their real URLs. Both versions extract identical text from all 17. The 3 unusable URLs were read live.
- One fresh Claude Opus 5.6 agent per task and version, with the published macOS builds. Agents chose their own commands. Every pleb run was logged, including each pass of a loop.
- Two conditions: with the skill each version ships, and with no skill, where the prompt names only `pleb fetch`.
- Answers were shuffled and graded without version labels.

## Results

| 20 runs per column | Skill, rc.11 | Skill, rc.12 | No skill, rc.11 | No skill, rc.12 |
| :--- | ---: | ---: | ---: | ---: |
| Correct answers | 20 | 20 | 20 | 20 |
| Page reads | 37 | 31 | 26 | 27 |
| Runs using `--find` | 3 | 7 | 0 | 0 |
| Runs giving `--find` several phrases | 0 | 7 | 0 | 0 |
| Command output, KB | 164 | 141 | 194 | 195 |
| Model cost at list price | $2.24 | $2.23 | $1.35 | $1.35 |

- **With the skill**, rc.12 used fewer reads on 6 tasks and more on 3 (exact p = 0.51), so the drop from 37 to 31 may be chance.
- **Without it**, the versions behave the same.
- Every answer was correct, so these tasks cannot show a gain in accuracy.
- Loading the skill raised cost by two thirds and added reads on these single-page tasks.

## Why agents read again

| No skill, both versions | Runs | Read the page again |
| :--- | ---: | ---: |
| Pages over 32 KB of text | 12 | 10 |
| Shorter pages | 22 | 0 |

In 7 of those 10 runs the agent had saved the page to a file to search it, and pleb had cut the saved copy.

## Which condition is real

Over the last 30 days, 370 session transcripts outside this repository ran pleb reads. None invoked the skill, 2 read its file, and 26 opened `--help`. The no-skill condition is the realistic one. Step C as written puts its examples in the skill and `--help`, where these agents would not see them.

In the same sessions, 264 reads with no size limit or selection went straight into `grep`. 195 of them searched the page and 69 only stripped lines with `grep -v`. On a page over 32 KB, `grep` then searches only the start, and drops the cut notice that step B prints. (Corrected on 2026-12-22. The first version counted both uses as searches, and most of these reads predate the default cut.)

## Recommendation

1. **Do not run the 60-task panel on A and B.** The pilot shows no effect to confirm in the realistic condition. Both still stand on their own: A fixed wrong absence certificates, and B shows failures through a pipe.
2. **Replace step C with step E: do not apply the default cut to a page that is saved or piped.** The cut protects an agent's context, but a saved or filtered page does not enter it. An explicit `--max-bytes` would still apply. pleb can tell the cases apart: Claude Code gives a displayed command one shared target for stdout and stderr, and a saved or piped page a separate one. `head` and `2>&1` need care.
3. **Test E on these 20 tasks without the skill.** Accept it if long pages read again fall from 10 of 12 to 4 or fewer and answers stay correct.

E changes what scripts receive, so it needed the owner's decision before 1.0. The owner approved it the same day.

## Step E result

**A saved or piped page now arrives whole, and no agent read a page twice.** On the six long pages the new build read again in 0 of 12 runs, against 9 of 12 for rc.12 run beside it. The target was 4 or fewer.

| Six long pages, no skill, 12 runs each | rc.12 | Step E |
| :--- | ---: | ---: |
| Runs that read the page again | 9 | 0 |
| Page reads | 22 | 12 |
| Tool calls | 22 | 16 |
| Output per run, KB | 9.7 | 8.9 |
| Model cost per run at list price | $0.078 | $0.070 |

The new build also ran the other 14 tasks twice, with one read each time. All 52 answers were graded correct without version labels, so accuracy still cannot separate the versions here. One rc.12 agent did not read again after the cut and filled the missing part from general knowledge, saying so.

### How pleb decides

The test proposed above, whether stdout and stderr share a target, would have failed in real use. Of 530 field reads with no cap or selection, 212 used `2>&1 |` and 185 used `2>/dev/null |`. Only 5 piped the page and left stderr alone. The first form shares a target although the page is piped. The second looks the same as a displayed page with stderr thrown away.

- **Pipe**: the page is whole if another process of the same user has the other end of the pipe as its standard input. A harness that captures output holds that end itself, so its page keeps the default cut. pleb looks up to three times over 10 ms because the shell may still be starting the reader. One look takes about 1 ms with 980 processes.
- **File**: the page is whole if the file was opened for overwriting, as `>` does. Claude Code opens its capture file for appending, so `>>` also keeps the cut.
- **Unclear**: the cut stays, along with the notice from step B. This covers `$(...)`, Windows, and sandboxes that hide other processes.

By command form, 517 of those 530 reads would now arrive whole.

### What this does not show

- A command such as `| cat` now shows a long page in full. The harness's own output limit is then the only one.
- Most agents here saved the page to a file, while field sessions mostly pipe it. Tests cover both, but the drop in repeat reads was measured mainly on saved pages.
- The same six pages suggested the change and tested it. The rescan of real sessions planned for January 2027 is the independent check.

## Field check

Added 2026-12-22. This replays searches from the last 30 days of real sessions against whole copies of the same public pages.

**An agent's own `--max-bytes` rarely hides anything. The default cut did.**

| Real searches replayed | Own `--max-bytes` | Default cut, since 2026-12-12 |
| :--- | ---: | ---: |
| Searches compared | 168 | 52 |
| Page longer than the limit | 9 | 10 |
| Found nothing, though the text was on the page | 0 | 3 |
| Found some matching lines and missed others | 7 | 4 |

- Agents choose large limits (median 30,000 bytes) and most pages are short (median 4.9 KB).
- As a control, forcing every limit down to 2,000 bytes hid a whole search term in 41 of the 168.
- None of the three agents whose search came back empty read that page again. Step E would have given all seven of these searches the whole page.

**The default cut did not cause the repeat reads in real sessions.** It landed on 2026-12-12. Agents read again after 16% of default reads before that date and 12% after it. Since then, pages over 32 KB were read again in 3 of 26 cases, and shorter pages in 12 of 136. Of 36 replayed searches that were followed by another read, 31 had already found something. Those agents were mostly asking the page a second question.

### What follows

1. Leave `--max-bytes` as it is.
2. Keep step E because it stops silent misses. Do not expect it to lower the repeat share.
3. Judge the January 2027 rescan by searches that return nothing although the text is on the page. The target is 0. The repeat share is not a sign of failure, so it should no longer be the goal.

### Limits of the check

- It covers 168 of 341 searches with an own limit. Most of the rest kept the URL in a shell variable, and those used larger limits (median 40,000 bytes).
- Pages were downloaded on 2026-12-21, so some differ from what the agent saw. Limits were applied as a plain byte prefix.
- 15 sessions supply the own-limit reads, and three of them supply most. The default-cut column rests on 10 long pages.

### Corrected count and January rule

Added later on 2026-12-22. **The default cut hid more than the table above says: 7 of 56 searches came back empty, not 3 of 52.** The first check skipped pages saved to a file, patterns containing `\$`, and pages rendered in a browser. It also applied the cut to today's page. The new check reads what each agent actually received.

| Searches of default reads | Before step E, from 2026-12-12 | First 8 hours after |
| :--- | ---: | ---: |
| Searches compared | 56 | 15 |
| Page longer than 32 KB | 17 | 3 |
| Only match lies past 32 KB | 7 | 1 |
| Of those, came back empty | 7 | 0 |

- The 7 come from 6 sessions, and each was read by hand. The one case after step E received the text.
- Searches with an own `--max-bytes`: 49 compared, none hidden by the limit. Three came back empty for another reason. All three were rendered shop pages piped with `2>&1 | grep`, which would also filter out a fetch error.
- One read of 483 captured the page in a shell variable, which step E still cuts.

The rescan is due on 2027-01-04. The rule is set now, before the data exists. It counts searches whose only match lies past 32 KB:

- **Pass:** at least 5 such searches and none came back empty.
- **Fail:** any came back empty and reading it by hand confirms the cut.
- **Undecided:** fewer than 5. Repeat two weeks later.

## Limits

- One run per cell, one model, and short single-page tasks. Real sessions are longer and may read the skill's advice from elsewhere.
- The no-skill repeat share was 13 of 53 reads, one of them a different page. The field scan found 28%. The two are close but not measured the same way.
- The page-length finding comes from 6 long pages. It has not been checked in the field.
- The first 40 runs were discarded. The harness refused shell variables, loops and saved files in 12 of them, which changed what agents did.
- The harness, tasks and transcripts are in the ignored `research/first-read/pilot/` directory.
