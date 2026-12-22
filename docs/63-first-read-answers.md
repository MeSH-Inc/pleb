# 63 — First-read answers

Date: 2026-12-21 · Baseline: `a566fec` (rc.11) · Status: steps A and B built on 2026-12-21. The [pilot](65-first-read-pilot.md) found no drop in repeat reads, so [step E](65-first-read-pilot.md#step-e-result) replaced step C and was built the same day. A [field check](65-first-read-pilot.md#field-check) found that repeat reads are mostly second questions, so the goal is now searches that miss text on the page. Step D is proposed.

**Goal.** An agent gets a verified answer, or an honest "not here", from its first call to a page. Today 28% of page reads repeat a page the agent already read in the same session.

**Start with `--find`.** It accepts one exact phrase, which covers 8% of the searches agents run on pleb's output. If an agent writes `--find 'price|stock'` out of `grep` habit, pleb certifies both words absent from a page that contains both. That is a wrong answer with a certificate on it, so it is worth fixing before 1.0 whatever happens to the rest of this plan.

## 1. What agents do today

Source: Claude Code sessions on one Mac over 30 days, excluding work in this repository. 1,245 distinct Bash calls ran 1,471 `pleb fetch` commands. 1,313 of the reads name their URL literally and can be compared.

| Measure | Count | Share |
| :--- | ---: | ---: |
| Reads that repeat a URL from the same session | 362 of 1,313 | 28% |
| Repeats in the same call or within 5 minutes | 325 of 362 | 90% |
| Commands that pipe the page into `grep`, `head`, `cut`, `sed` or `tail` | 1,133 of 1,471 | 77% |
| Commands that discard stderr | 390 of 1,471 | 27% |

One project accounts for 63% of the comparable reads. Its repeat rate is 26%. The other projects together repeat 30%, so the problem is not specific to it.

**What changed on the repeat read:**

| Repeat read | Count |
| :--- | ---: |
| Same read, different filter after the pipe | 84 |
| Narrowed with `--section`, `--find`, `--focus` or `--offset` | 75 |
| Added a browser, scroll or reveal | 29 |
| Outline first, then a section (the documented two-step) | 17 |
| Switched to `--raw` | 13 |
| Identical | 35 |
| Other flag changes, about half of them a different byte cap | 109 |

Across all rows, 68 repeats raised `--max-bytes`.

**What agents search for.** 700 commands use `grep`. 201 of them only delete lines, usually blank ones. The other 499 search the page:

| Search | Count | Share | Pleb equivalent today |
| :--- | ---: | ---: | :--- |
| Digits or a currency sign, often with words | 190 | 38% | None |
| Several plain phrases | 140 | 28% | None |
| Headings or line starts | 88 | 18% | `--outline` for headings |
| Other pattern | 42 | 8% | None |
| One plain phrase | 39 | 8% | `--find` |

## 2. Why the first read falls short

Each cause below was reproduced on rc.11.

1. **`--find` cannot ask the question.** It matches one literal phrase and rejects a second `--find`. It can express 39 of the 499 searches above.
2. **A pattern typed into `--find` returns a false-looking certificate.** `--find 'price|stock'` on a page with both words prints `No matches for "price|stock" (certified absent across complete clean document)`.
3. **A pipe hides failure.** A failed read exits `7` on its own. Piped into `grep` it exits `1`, the same as "no match". Piped into `head` it exits `0`.
4. **A pipe hides truncation.** `Next-Offset` goes to stderr. The `[... truncated]` mark is the last line of stdout, which `head` and `grep` both drop.
5. **`head` cuts far more than agents likely expect.** On 30 frozen real pages capped at 8,000 bytes, 43% of the lines are blank (median). `head -40` keeps 2,117 of 7,891 bytes. 588 commands set `--max-bytes` and then cut the result again.

The page cache is a smaller matter. It served 9 of 42 second reads, one page per host. A hit saves time and an origin request, but the agent still spends the extra call.

## 3. Changes, in order

### A. Let `--find` take several terms

- Accept repeated `--find` on the CLI, and a string or a list on MCP. Up to 8 terms.
- Report each term separately, with its own match count and `certified_absent`. The top-level `certified_absent` is true only when every term is absent.
- Return matches from all terms in document order, with their headings, inside one byte cap. Every matched term gets one excerpt before any term gets a second.
- When a term contains `|` or other pattern syntax and matches nothing, never certify it silently. Say that `--find` is literal and show the repeated form.
- When an absent term does occur in the page's raw bytes outside the checked scope, say so. Hidden product metadata is the known case. Reading that metadata properly is a separate hill.

Several terms raise coverage from 39 to 179 of the 499 searches (36%). Digits and currency are the largest group left, but nearly all of the price searches come from one project. Test a small named class such as "amount" on the development tasks, and add it if plain terms miss prices there. Avoid a general regex option, which would make absence certificates hard to interpret.

**Limits to respect.** The MCP catalog has 143 bytes left in the full profile and 238 in core. Additive output fields are allowed by [STABILITY.md](../STABILITY.md).

**As built.**

- MCP advertises a list and still accepts a string. The catalog now has 22 bytes left in the full profile and 197 in core, so step C cannot add catalog text without trimming some first.
- A term without a literal match is also read the way `grep` would. Where that gives a short list of plain forms (`price|stock`, `^Cost`, `total$`, `colou?r`, `nozzle*`, `Don.t`, `[Uu]pdated`), pleb looks those up. If none is on the page, both readings agree and absence stays certified. Other syntax, such as `.*`, `[0-9]` or `[^)]*`, is never certified. A sign counts as syntax only where a pattern would use it, so `C++`, `US$`, `8.5` and `^1.2.3` stay plain text.
- The first version (`2b406d4`) handled only `|`, escapes and a few unmistakable signs. Checked against 611 patterns that agents had really typed, on the 102 saved pages, it still gave 218 wrong certificates in 24,154 checks. The current rule gives 0. The price is caution: 30% of the checks are now left uncertified although the pattern does not match, up from 22%, nearly all because the pattern has syntax pleb does not evaluate. The rule was written with those patterns in view, so new spellings may still slip through.
- The check outside the scope covers HTML text, JSON blocks and descriptive attributes. It ignores scripts, styles, class names and URLs. It does not change the certificate, which still covers only the checked scope.
- On the 102 saved real pages, 816 one-term reads gave the same reply as rc.11. The focus budget gate stayed at 180 of 180.
- The [20-task pilot](65-first-read-pilot.md) found that agents use several phrases only after reading the skill, which real sessions almost never do.

### B. Keep the outcome visible through a pipe

For Markdown and text output when stdout is not a terminal:

- **Failure.** Print one line on stdout naming the outcome and exit code, as well as the stderr message.
- **Truncation.** Put the notice first, with the bytes shown, the total and the next offset. Keep the mark at the end.

JSON, `--raw` and `--output` do not change. This helps `head`. It cannot help `grep`, which still drops the line, so A is the real fix there.

This adds text to stdout that some scripts may treat as page content, so it needs the owner's decision before 1.0 (§6).

**As built.** Approved on 21 December 2026.

- The lines appear only when stdout is a pipe that does not also carry stderr. That is narrower than "not a terminal". With `2>&1 |` the cues are already in the pipe, and a redirected file keeps the page alone, as `-o` does.
- In the 30-day scan, 906 of 1,191 piped reads merged stderr and so already carried the cue. The change helps the other 285 (24%).
- The notice counts toward `--max-bytes`. The cutter leaves room for it, so the offset stays exact. Caps under 896 bytes omit it.
- A `--focus` query that matches nothing falls back to the start of the page. The line then says so, because `--offset` is refused together with `--focus`.
- `-q` turns the lines off. Command-line parsing errors do not get one: they were 4 of 110 errors seen in the scan.
- On 60 saved pages cut at 8,000 bytes, `head -40` now shows the cut on all 60. It showed on 1 before.
- A reader that closed the pipe early made pleb panic with exit code `101`. That is fixed too.

### C. Make the second call precise when one is needed

- In the truncation notice, name the largest headings left out, with their sizes and selectors. The agent can then ask for a section instead of guessing a larger cap.
- In the bundled skill and `--help`, show the pleb form of the three common habits: several terms, a byte cap instead of `head`, and `--section` after a cut.

### D. Serve quick repeats locally

Of the 33 second reads that missed the cache, a separate request showed these headers:

| Header seen | Pages |
| :--- | ---: |
| `no-store`, alone or with others | 10 |
| `Set-Cookie` or `private`, without `no-store` or an unsupported `Vary` | 13 |
| An unsupported `Vary`, without `no-store` | 6 |
| Expired at once, or no reason seen | 4 |

`no-store` stays uncached. The 13 pages are refused by pleb's own rule, which is stricter than HTTP requires of a private cache. Relaxing it could raise hits from 9 to about 22 of 42. The rule looks intended to keep personalised pages off disk, so leave it alone unless the owner chooses otherwise. This step does not count toward the goal.

## 4. How to judge it

**Main measure.** The share of tasks with a verified answer, or a correct "not available", after one page call and at most 4,000 tokens. Count tokens and calls for the whole trace.

**Panel.** 60 tasks drawn from the kinds of page agents actually read:

- Shops and small business sites, government pages, developer docs, package registries and PDFs.
- At least 12 pages not in English.
- At least 10 questions the page does not answer, and 8 pages that are blocked or missing.
- Written by agents that have not seen this document or the source. Freeze the page bytes.
- Use 20 tasks to develop against. Hold back 40 and score them once.

**Arms.** Fresh agents run each task with rc.11 and with the candidate, using the skill that ships with each. They choose their own commands, because the failure is in what agents reach for and a scripted run would hide it. Run each task three times per arm and score it by majority.

**Accept** a change when, on the 40 held-back tasks:

- it gains at least 8 more tasks than it loses, with a two-sided exact p below 0.05;
- no absence certificate is wrong, and no blocked page is treated as usable;
- tokens per verified answer do not rise.

**Stop.** If A and B together miss that bar, record the result and drop C. The repeats would then come from how agents work and not from what pleb returns.

**Standing gates.** `ratchet == 1.000`, the [focus panel](56-real-page-focus-ablation.md) unchanged at every cap, and [focus_budgets.py](../bench/task_eval/focus_budgets.py) at 180 of 180.

**Field check.** Rerun the session scan two weeks after release. Look for a repeat rate under 20%, reported per project, and for piped commands falling from 77%. Treat it as a sanity check, since the mix of work changes from month to month.

## 5. Order of work

1. Capture the `price|stock` certificate as a frontier fixture, then land A with its inverse controls: a page that really contains a literal `|`, and one term present while another is absent.
2. Build the panel and score rc.11 on the development tasks.
3. Land B if approved, then score A and B on the held-back tasks.
4. Do C only if step 3 passes.

A changes the find contract on the CLI, MCP and schema together, so one worker should own it.

## 6. Decisions for the owner

| Decision | Recommendation |
| :--- | :--- |
| Print failure and truncation lines on stdout when piped (B) | Yes, before 1.0. Approved and built |
| Cache pages that send `Set-Cookie` or `private` (D) | No for now. It saves time but no calls |
| Hold 1.0 for this | Only for the misleading certificate in A |

## 7. Limits of the evidence

- One person's machine, one agent product, 30 days. Codex and other harnesses are not counted.
- Counts come from matching text in shell commands. Reads that build the URL in a loop or variable are missed. MCP reads are not in the tables.
- Repeated reads are not all waste. The two-step outline is documented, and some repeats check for changes.
- Transcripts log some calls twice. The figures here count each call once. An uncorrected count gives 37%.
- The cache reasons come from a second client and may differ from what pleb received.
- The scan scripts read private sessions and stay local in the ignored `research/first-read/` directory.
