# 36 — WebMainBench Hill-Climb Protocol

Status: proposed 2026-12-13; tail guard, recall-drop opening and holdout look count added the same day from `docs/37`, and the holdout was re-split into holdout and a sealed vault before any wave ran. The first measurement is `docs/35` §A13 (`pleb 1.0.0-rc.3` at `a0a1672`); the reference for the next climb is `main` at `1a3d497`, re-scored in the same section. Harness and pins are in `bench/webmainbench/README.md`.

This protocol governs how `pleb`'s extraction is improved against WebMainBench. It extends `docs/02` (two-tier corpus, lexicographic Pareto gate, generator–verifier separation, subtraction passes) and `AGENTS.md` (three-tier iteration); where this document is silent, those apply.

## 1. Purpose and the risk it manages

WebMainBench is 7,809 real pages with human-annotated main content. That is large enough to tune against and therefore large enough to overfit. The ratchet corpus has 128 hand-written contracts that encode *why* an output is right; WebMainBench only says *how close* the output is to one annotator's answer under one tokenizer.

So the two are kept in different roles:

- **WebMainBench finds hills and measures them.** It is never a test in `cargo test` and never a source of fixtures by copy.
- **The ratchet corpus holds the ground gained.** Every accepted change lands as a structural rule with a sanitized fixture and an inverse test, exactly as today.

A change that raises the benchmark score without a fixture explaining the mechanism is rejected.

## 2. Metrics

All numbers come from `bench/webmainbench/score.py` and the benchmark's own scorers.

| Role | Metric | `main` at `1a3d497` (dev / holdout / open) | Barrier 1, `4b624a7` |
| :--- | :--- | :--- | :--- |
| **Climb metric** | ROUGE-5 F1, `pleb-article-md-renorm` | 0.7192 / 0.7231 / 0.7222 | 0.7242 / 0.7283 / 0.7273 |
| **Published metric** | ROUGE-5 F1, `pleb-article-md` | 0.6688 / 0.6714 / 0.6708 | 0.6752 / 0.6770 / 0.6766 |
| Recall guard | ROUGE-5 recall, `pleb-article-md-renorm` | 0.8235 / 0.8221 / 0.8224 | 0.8300 / 0.8287 / 0.8290 |
| Tail guard | Pages with ROUGE-5 recall < 0.50, `pleb-article-md-renorm` | 152 / 483 / 635 | 137 / 442 / 579 |
| Default-scope guard | ROUGE-5 F1, `pleb-clean-md` | 0.6349 / 0.6383 / 0.6375 | 0.6364 / 0.6391 / 0.6385 |
| Structure guards (545 subset, open: 434 pages) | `code_edit`, `table_edit`, `table_TEDS`, `text_edit` | 0.8014, 0.3821, 0.5669, 0.7753 | 0.7918, 0.3853, 0.5725, 0.7870 |
| Formula metric (545 subset, open) | `formula_edit`, no-LLM scorer | 0.1749 | 0.2277 |
| Cross-benchmark guard | Scrapinghub F1, `--scope article --format text` (`docs/35` §A11, §A12) | 0.911 | 0.912 |

**Formula fidelity diagnostic** (not a gate). `formula_edit` averages over every page where the reference or the output yields a formula. On the dev subset that is 66 pages, and on 40 of them the reference has none: the scorer pairs two bare prices (`$400 … $900`) into a formula, or reads `pleb`'s escaped `\[text\]` as display math, and the page scores 0. A change can therefore raise `formula_edit` by removing pages from the denominator without recovering any math. Every formula commit also reports the mean over pages whose reference contains a formula (26 on dev), which is the number that tracks math fidelity: 0.4356 at `1a3d497`, 0.6599 at `e572b1c`, 0.6605 at `4b624a7`. Escaping every literal `$` to move the first number is a dialect change under the rule below; escaping it only in documents where the writer has emitted TeX spans is not, because there the sign is ambiguous to a reader.

Why the climb metric is the renormalised row: the published row loses about 0.05 to Markdown dialect (fenced code, pipe tables, list markers) against a reference produced by `html2text`. Climbing that would mean making `pleb`'s Markdown look like `html2text`'s, which is worse for agents. The renormalised row removes dialect and leaves content selection. The published row is reported at every barrier and must not fall, but it is not optimised directly.

Why there is a tail guard: mean recall hides pages that lost their body. The A12 change moved 18 dev pages below 0.50 recall (134 → 152) while raising F1 and passing the collateral check (`docs/37` §3.1). For an agent a page missing half its content is a wrong answer, not a 0.5.

**Changing `pleb`'s Markdown dialect to raise the published score is out of scope for this protocol.** A dialect change needs its own justification from agent-task evidence (`bench/task_eval`, SREP).

## 3. Dev, holdout and vault

The dataset is split by page id on `b = sha256(track_id)[:8] % 5`. The split was fixed on 2026-12-13, before the first wave, and does not change again:

- **Dev** — `b == 0`: 1,497 pages of the full set, 103 of the 545 subset. Authors may open these pages, read outputs, and derive fixtures from them.
- **Holdout** — `b` in 1–3: 4,723 pages (331 of the subset). Scored at every wave barrier, never read. Nobody opens a holdout page, its ground truth, or `pleb`'s output for it, and `compare --worst` is run on dev only.
- **Vault** — `b == 4`: 1,589 pages (111 of the subset). Never read, and scored only for a milestone claim (§8).

**Open** means dev plus holdout (6,220 pages, 434 of the subset); it is what routine runs score. `score.py` defaults to `--split open` and refuses `--split vault` and `--split all` without `--milestone-claim`.

Why a vault: the holdout is consulted at every barrier and inside the revert loop, so it wears out as evidence (`docs/37` §1 G4). The vault is consulted at most a handful of times over the whole climb. Until this re-split the vault pages were part of the holdout, so they are included in the two full-set scorings recorded in `docs/35` §A13 (`a0a1672` and `1a3d497`, both before any climb under this protocol). No vault-only number has been computed and no vault page has been opened.

Rules:

1. Holdout is scored only by the verifier and only at a wave barrier (§6), not per commit. The vault is scored only by the verifier and only under §8.
2. Only aggregate holdout and vault numbers are recorded: the summary table and the `compare` table. No per-page listing. Result files from full-set runs made before the re-split contain vault rows; they are aggregated only through `score.py`, which enforces the split.
3. If someone inspects a holdout or vault page, it is recorded in the wave's entry in `docs/35` and the result for that split is reported as contaminated from then on.
4. The calibration baselines (`trafilatura-html-md`, `readability-html-md`, `magichtml-html-md`) run beside every scored `pleb` row. If any drifts more than 0.002 from its recorded value on the same split, the run is invalid and nothing is concluded from it.
5. Holdout looks are counted. Every scoring of the holdout split, including each re-score inside the §6 revert loop, adds one to a running total kept in the `docs/35` §A13 wave table. The total stands at 2 (`a0a1672`, `1a3d497`). Past 20, holdout gains are reported as adaptive in the wave table and only the vault counts as unadapted evidence.

## 4. The loop for one hill

This is the Tier 1 flywheel from `AGENTS.md` with a benchmark step at each end.

1. **Pick.** Run `report --split dev` and choose a failure class from §7. Use `compare --worst` against the previous run, or sort dev pages by lowest F1 within the class, and read 10–20 of them.
2. **Name the pattern.** State the defect as an HTML, ARIA or CSS pattern, not as a site. It must appear on at least 3 dev pages from at least 3 registrable domains. If it does not, it is not a hill; pick another.
3. **Fixture first.** Write a minimal reproducer under 15 KB in `tests/corpus/frontier_<slug>.html` with the line-1 contract. The fixture is written from scratch around the pattern with placeholder prose; no dataset page, ground truth or third-party text is copied into the repository. Confirm `ratchet == 1.000` with the new `frontier` failure recorded before touching `src/`.
4. **Structural fix** in `src/extract/` with an inverse false-positive test (a page that looks similar and must keep the content). No host names, no class-name lists taken from benchmark pages, no entries in `data/site-rules.json`.
5. **Local gate.** `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, `cargo test --features cronet`, `ratchet == 1.000`, `untyped_error_matches == 0`.
6. **Dev gate** (§5). Build a release binary from the clean candidate commit, run the `rouge` track on dev with the pleb strategies and calibration baselines, and run `compare` against the dev run of `main`.
7. **Promote** the fixture to `ratchet` and land on `main`.

A candidate gets two attempts at the dev gate. After the second failure the branch is reset and the hill is re-scoped or shelved with a note, per `docs/02` §4.1.

## 5. Acceptance gate for a climb commit

Compared against `main` on the dev split. All conditions must hold.

1. **Standing gates** pass (`AGENTS.md`).
2. **Mechanism**: at least one fixture moves `frontier → ratchet`, and the commit message names the pattern.
3. **Gain is real**: for the climb metric, the lower bound of the paired bootstrap 95% interval on ΔF1 is above 0.
4. **Recall is kept**: Δrecall on the climb metric ≥ −0.005. A precision gain bought with recall is the cheapest way to move this score and is the failure `pleb`'s users would notice.
5. **The tail does not grow**: the tail guard count on dev is no higher than on `main`, after discounting pages that entered the tail without losing main content. Every dev page that newly falls below 0.50 recall is opened. It is discounted only if what the candidate removed is chrome that the annotation happened to include (player controls, share bars, navigation), and its track id, what was removed and the verdict are written into the climb's entry in `docs/35`. A page that lost body text counts, and one such page fails the condition. The test is the one condition 6 applies to losers; a bare count would reject a commit for removing chrome the annotator marked.
6. **No content removed**: every dev page that loses more than 0.10 F1 or more than 0.10 recall on the gated row is opened (`compare --worst` lists both), and its `main` and candidate outputs are compared against the annotation. Each gets one verdict, written with its track id into the climb's entry in `docs/35`:
   - **Deletion**: annotated text in `main`'s output is absent from the candidate's. A line changed only by inserted text is not absent. One such page rejects the commit.
   - **Addition**: nothing annotated is absent; the candidate kept or added text the annotation leaves out (chrome, or structure the ROUGE reference drops).
   - **Chrome removal**: only text the annotation happens to include as chrome is absent (player controls, share bars, navigation, as in condition 5).

   Pages gaining more than 0.10 F1 are gainers. Pages losing more than 0.10 F1 with an addition or chrome-removal verdict are losers; a page opened only for its recall loss is not. When 10 or more pages move by more than 0.10 F1 in either direction, losers number at most one fifth of gainers. When fewer move, one page decides a ratio, so losers number at most half of gainers, rounded up. An addition loser whose targeted structure metric on the 545 subset rose (restored formulas, kept table cells) is not counted.
7. **Other rows hold**: published metric ΔF1 ≥ 0, default-scope guard ΔF1 ≥ −0.002.
8. **Line ceiling** from `docs/02` §2.3: Δ logical code lines ≤ min(120, 60 × newly solved fixtures).

Commits aimed at a structure metric (tables, formulas, code) use the 545 subset instead: the targeted metric must rise on the 103-page dev subset, no other structure guard may fall by more than 0.01 there, and conditions 1, 2, 4, 5, 6 and 8 still apply on the full dev split. The dev subset is small (code-bearing pages number in the low dozens), so structure gains are provisional until the barrier. For these commits condition 6 is counted on the published row, not the climb row, and every page losing more than 0.10 F1 on either row is still opened. The climb row re-renders Markdown through a renderer that does not know math or other raw structure, so a commit that makes structure more faithful can lose points there with no content removed; H1 did (`docs/35` §A15).

**Amendment to condition 6** (owner-approved 2026-12-14). The earlier wording counted losers by F1 alone and opened only pages losing more than 0.30 recall. It needed a waiver in each of two waves, the second for a page that lost no text (`docs/35` §A16, §A18), and it did not open `9f41cc03`, whose linked result rows `eb96eee` removed (F1 −0.070, recall −0.154). The amendment makes removed body text the rejecting test, opens every page losing 0.10 recall, and keeps a precision ratio that one page cannot decide. Checked against earlier commits: `eb96eee` would have opened six pages, `9f41cc03` among them, and been rejected or waived; the A16 repair would have opened four more pages than it did (`1319991f`, `f474742c`, `13114a0b`, `6646ed4b`), and `7c990955` still rejects it, so its waiver stands; the image-alt TeX commit (`eb6862d`, landed as `13f9ad4`) passes without one, since its only loser gained formulas the 545 reference confirms. It was drafted while the H2 candidate `58360a5` was waiting, which fails the old ratio (1 loser against 4 gainers) and passes the new one; that candidate is still gated against `main` like any other.

Subtraction commits follow `docs/02` §2.3 unchanged, plus: climb metric ΔF1 ≥ −0.001 on dev and condition 5.

**Repair commits** (owner-approved 2026-12-14). A commit whose purpose is to restore content that an earlier commit removed may land without a significant F1 gain. It replaces condition 3 with: the lower bound of the ΔF1 interval on the climb metric is at or above −0.001, Δrecall on the climb metric is above 0, and the tail guard count is strictly lower than on `main` with no discounts used. Every other condition applies unchanged. The commit message and the `docs/35` entry name the earlier commit being repaired. A repair counts towards the wave's commit total.

**Waivers.** A waiver lets one named commit land despite a failed condition. It changes no rule, is granted only by the owner, and is recorded here in its own commit before the commit it covers lands.

| Date | Commit covered | Condition waived | Why | What still checks it |
| :--- | :--- | :--- | :--- | :--- |
| 2026-12-14 | Article-root repair of `1a3d497` (`7805e0d` on `swarm/article-root`, before rebase) | Condition 6, both parts: 11 dev pages lose more than 0.10 F1 against 24 gaining (limit 4), and `7c990955` loses annotated body text (a member list whose names are links) | Against `e572b1c` on dev it moves the tail guard 153 → 137 and recall +0.0081 with ΔF1 +0.0037 [+0.0006, +0.0072]; ten of the eleven losers gained chrome and lost no content; `main` already carries the content losses of `1a3d497` that this repairs | The candidate was edited after its losers were seen and its thresholds were searched on dev, so the barrier 1 holdout comparison and overfit test (§6) decide whether it stays. `7c990955` is captured as a `frontier` fixture for the H2 remainder |
| 2026-12-14 | Formula-renderer image alt text as inline math (`eb6862d` on `swarm/h1-imgtex`, before rebase) | Condition 6, ratio part only: on dev one page loses more than 0.10 F1 on the published and climb rows and none gains (limit 0) | The one moved page, `96601067`, lost no text: every changed line is the same sentence with its formulas restored (output 8,990 → 10,195 characters). The full-set ROUGE reference was made by `html2text`, which drops formula images, so restored math counts against precision there; the 545-subset reference contains the formulas, and on it that page's `formula_edit` rises 0.054 → 0.530 and `text_edit` 0.801 → 0.903. Aggregate dev ΔF1 −0.0001 on all three rows, tail guard unchanged, no page loses 0.30 recall | Barrier 2 holdout comparison and open-subset structure guards. This is the second waiver of condition 6 in two waves; §10 item 5 records the rule question |

### 5.1 Rules for running the gate

1. **The base is current `main`.** If a commit touching `src/extract/` lands after a candidate's dev gate was run, the candidate is re-scored against the new `main` before it lands. A14 and A15 were each gated against `1a3d497` and never measured together; the first barrier is where that is found out.
2. **A gate amendment is its own commit.** A change to this document that a candidate needs in order to pass lands first, separately, with the owner's approval recorded in its commit message. It never rides in the commit it enables. A14 (condition 5 discount) and A15 (condition 6 on the published row) each amended the gate in the commit that would otherwise have failed it; both amendments are re-read by the verifier at the first barrier.
3. **Discounts are provisional.** A condition 5 discount is the author's verdict on a page the author benefits from discounting. The verifier re-opens every discounted page at the barrier (§6). An overturned discount is a condition 5 failure for that commit.
4. **Threshold searches are recorded.** When a numeric threshold was chosen by trying values on dev, the `docs/35` entry lists the values tried and the score at each. Each value tried is a look at dev.
5. **Fixture count.** A commit that adds or removes a file in `tests/corpus/` updates the count stated in `README.md`; `tests/cli_tests/documentation.rs` checks it.
6. **Explicit binary.** Ad hoc checks name the binary under test by path. A Homebrew `pleb` earlier on `PATH` is a different build.

## 6. Wave barrier

A wave is 3–6 accepted climb commits or one week, whichever comes first. At the barrier the verifier, who authored none of the wave's commits:

1. Builds a release binary from a clean worktree of `main`.
2. Runs the `rouge` track and the `fine` track on `--split open`, with calibration baselines.
3. Runs `compare` on the holdout split against the previous barrier's run.
4. Re-scores Scrapinghub (`docs/35` §A11).
5. Has the whole-repo subtraction pass run by the owner of the files concerned and audits it under the subtraction gate (§5); the verifier does not author it.
6. Re-opens every dev page discounted under condition 5 during the wave, and every dev loser a climb entry in `docs/35` records as not opened.
7. Appends one row to the wave table in `docs/35` §A13: commit, climb metric and published metric on dev, holdout and open, the tail guard on dev and holdout, the four structure guards, `formula_edit`, Scrapinghub F1, the number of condition 5 discounts used and overturned, and the holdout look total (§3 rule 5).

**Overfit test.** Let `g_dev` and `g_hold` be the wave's gain on the climb metric. The wave stands if `g_hold ≥ 0.5 × g_dev` and the holdout interval's lower bound is above 0. Otherwise the wave's commits are reverted one at a time, newest first, re-scoring dev and holdout (aggregates only), until the test passes; reverted fixtures return to `frontier`.

**Guard test.** Scrapinghub F1 must not fall by more than 0.005, and no structure guard on the open part of the 545 subset by more than 0.01. The tail guard count on holdout must not rise by more than 5 pages (0.1% of the split) against the previous barrier; the reference after barrier 1 is 442. A breach of any of these is handled the same way.

**Discount test.** If the verifier finds body text removed on a discounted page, the commit that used the discount is reverted first, before the overfit test is read.

## 7. Hills, in climbing order

Sizes come from the first measurement at `a0a1672` (`docs/35` §A13), on the full set and full subset, unless a row says otherwise. Targets are read on the open set and open subset, whose references are in §2. Order is by expected gain per unit of risk.

| # | Hill | Evidence at baseline | Seam | First target |
| :-- | :--- | :--- | :--- | :--- |
| H1 | **TeX escaped inside math delimiters** | `formula_edit` 0.186 against 0.29–0.31 for other heuristics; 66 of 98 TeX-bearing subset pages affected | `src/extract/` Markdown writer | `formula_edit` ≥ 0.31 with no other guard moving. Landed 2026-12-14: dev `formula_edit` 0.174 → 0.264 |
| H2 | **Article root: recover split bodies, then trim further** | The A12 descent gained +0.019 and holds on holdout, but 60 of 1,497 dev pages lose more than 0.10 recall (14 lose more than 0.50) where the body spans sibling containers. Before it, 25.3% of pages were over-inclusion with median output 1.16× annotated length | `src/extract/dom.rs` `narrow_article_root` and pruning | First: dev recall back to ≥ 0.835 and the tail guard back to ≤ 134, with no F1 loss. Then: climb metric +0.02 |
| H3 | **Layout tables and table-adjacent chrome** | Table-tagged pages (47% of the set) score 0.571 against 0.726 without | table classification, data versus layout | Table slice +0.03 on dev |
| H4 | **Misses** | 252 pages (3.2%) below 0.2 on both precision and recall; 7 empty outputs | root selection fallbacks | Halve the dev miss count |
| H5 | **Comment and thread boundaries** | Conversational pages: precision 0.544 at recall 0.783; already the best heuristic row | thread structure | Conversational slice +0.02 without recall loss |
| H6 | **Table fidelity** | `table_edit` 0.338, `table_TEDS` 0.518; model leader 0.678 / 0.739 | table writer | `table_edit` ≥ 0.40 Shelved 2026-12-14: the gap is mostly H3 and the metric's HTML convention (`docs/35` §A19) |

H1 goes first because it is narrow, mechanical and nearly free of selection risk, which makes it the right dry run for the gate itself. H2 is the largest and is the same work as `docs/35` §B4 item 1. Its first step is already known: the A12 change was tuned on Scrapinghub alone, where recall did not move, and the re-score here found the recall it costs on other page shapes. Further article-root changes should pass this gate before landing so that one benchmark's blind spot is not paid for on the other.

Not hills under this protocol: Markdown dialect (§2), language-specific tokenisation, and the 2 pages whose recorded URL carries userinfo (rejecting credentials in `--url` is intended; the harness could strip them, but two pages do not move the score).

## 8. Targets and stopping

| Milestone | Climb metric (all) | Published metric (all) | Meaning |
| :--- | ---: | ---: | :--- |
| First measurement (`a0a1672`) | 0.704 | 0.653 | Level with Readability |
| `main` at `1a3d497` | 0.723 | 0.672 | Above Readability, below magic-html |
| M1 | 0.735 | ≥ 0.680 | Clear of every re-run heuristic baseline on content selection |
| M2 | 0.765 | ≥ 0.714 | Published score passes magic-html |
| M3 | 0.80 | ≥ 0.75 | Best deterministic extractor on the board by a margin |

The milestone columns are full-set numbers, because that is what the leaderboard publishes. Between claims, progress is read from the open set, which sits within 0.001 of the full set at `1a3d497` (0.7222 against 0.7231).

**Milestone claim.** When the open-set numbers reach a milestone, the verifier scores the vault once: `report --split vault --milestone-claim` on the retained `1a3d497` run and on a run of the claiming commit, then `compare` between them, then the same for `--split all`. The claim stands if the full-set numbers meet the row and the vault gain on the climb metric is at least half the holdout gain since `1a3d497`. If it does not stand, the result is recorded and no commit is reverted on vault evidence; reverting until the vault passes would turn it into a second holdout. Each claim is one vault look, recorded in `docs/35` §A13. There are three milestones, so the vault is expected to be scored three times.

The model-based rows (0.85–0.91) are not a target. Reaching them heuristically would take site-shaped rules, which §4 forbids.

Stop and re-plan when two consecutive waves each gain less than 0.005 on holdout, or when a wave fails the overfit test twice. At that point the remaining gap is more likely annotation convention than extraction error, and the next step is a sampled disagreement audit on dev rather than another wave.

## 9. Roles and concurrency

- Single-hill work is Tier 1: one agent on `main`.
- One author at a time per extractor file. `src/extract/dom.rs` and `src/extract/html_markdown.rs` each have a single owner between barriers, named in the assignment table below; a hill that needs both waits until both are free. Other sessions hand notes to the owner instead of editing.
- Between a wave's last accepted commit and the end of its barrier, no commit touching `src/extract/` lands.
- When five or more frontier fixtures from this protocol are open, run a Tier 2 wave: `corpus-verifier` owns `tests/` and the barrier, `author` climbs, `shepherd` rebases and runs the subtraction pass.
- Authors never run the holdout or vault split. The verifier never authors `src/` changes in the same wave.
- Benchmark runs use a binary built from a clean worktree of the commit under test, never the main checkout's `target/`, because other sessions leave uncommitted edits there. Offline `pleb extract` does not need the `cronet` feature.
- The dataset, checkouts, virtual environment and result directories live outside the repository (`/Volumes/rabbitx10/build/wmb` when present).

Assignments after barrier 1 (owner-approved 2026-12-14). Sessions are named by their title in the desktop app; an assignment lapses at the next barrier unless renewed.

| Order | Hill | Session | Files |
| :-- | :--- | :--- | :--- |
| 1 | H2 remainder: wrong dominant container, link-heavy bodies, landmark-free root fallback | "Hills climbed record and SOTA comparison" | `src/extract/dom.rs` root selection |
| 1 | H1 remainder, starting with a per-page classification of the dev `formula_edit` residue before any code; then H6. H1 steps 1 and 2 landed (`docs/35` §A17, §A18); MathML without a TeX annotation sized at about 45–55 logical lines for 2 dev-subset pages, not started (the condition 6 amendment, `bee4b99`, removed the waiver it would have needed); H6 shelved (§A19) | "Pleb vs Trafilatura comparison" | `src/extract/html_markdown.rs` |
| 2 | H3: data versus layout tables | "Permissive license rivals analysis" | `src/extract/dom.rs` prune pass, probably `src/extract/html_markdown.rs`; starts when both owners above have landed or shelved |

Barrier 1 verifier: the "Goodharting risks in Pleb benchmarks" session, which authored no `src/` change in the wave.

## 10. Open questions

1. The 103-page dev subset is thin for structure metrics. If H1 or H6 gains prove too noisy to gate on, move the 545 subset to a 40/60 split before the first structure wave lands, not after.
2. The published 545 leaderboard uses an LLM to split formulas. A one-off LLM-scored run would make `formula_edit` and `overall` comparable to the published rows; it costs API credit and sends benchmark pages to a provider, so it needs an explicit decision.
3. The renormalised row depends on Python-Markdown, which is not math-aware: it strips the backslashes from `\(…\)` and `\[…\]` and reads `_` inside `$…$` as emphasis. Raw TeX therefore costs the climb row about 0.0004 on dev. Holding math spans out of the round trip was tried and dropped: without knowing which pages ship a typesetter it holds price pairs too and moved the dev baseline by 0.0044. A correct fix needs the harness to detect the typesetter itself, and must land with a re-baseline in one commit, separate from any `src/` change.
5. Resolved 2026-12-14: condition 6 now rejects on removed body text and applies its loser ratio by verdict (§5, "Amendment to condition 6"). It replaced the subsequence test proposed here, which a line edited in place (restored formulas) would fail.
4. The per-page bootstrap in condition 3 treats pages as independent. Resampling by host widens the dev interval by about 9% (`docs/37` §3.2), which is not worth a rule. Re-check before gating on any slice under about 200 pages.
