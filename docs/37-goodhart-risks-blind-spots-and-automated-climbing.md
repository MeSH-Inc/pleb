# 37 — Goodhart Risks, Benchmark Blind Spots and Automated Climbing

Status: analysis and proposal, 2026-12-13. Measurements in §3 are from the dev split only, comparing the recorded runs of `a0a1672` and `1a3d497` (`docs/35` §A13). The gates that came out of it are in `docs/36` §2, §3, §5 and §6. Everything in §4 and §5 is a proposal; nothing there is built.

`pleb` is now climbed against two extraction benchmarks (Scrapinghub, WebMainBench) on top of the ratchet corpus and SREP. This document records where those scores can be raised without `pleb` getting better, what they do not measure at all, and which machine-learning methods could automate the climbing without making the first problem worse.

## 1. Where the score can rise without the product improving

| # | Risk | Evidence | Status |
| :-- | :--- | :--- | :--- |
| G1 | **Annotator convention.** ROUGE F1 against one annotation scheme rewards matching that scheme's view of titles, bylines, captions and comments. | The A12 change was tuned on Scrapinghub, where recall did not move, and cost 0.017 recall on WebMainBench dev. | Partly managed: cross-benchmark guard, `docs/36` §8 stopping rule. §5.1 here removes the annotator. |
| G2 | **Symmetric metric, asymmetric harm.** An agent that is silently missing the body is far worse off than one reading extra chrome, but F1 prices both the same, and a mean hides the tail. | §3.1: A12 pushed 18 dev pages below 0.50 recall and passed every `docs/36` §5 condition as then written. | **Gated**: tail guard, `docs/36` §2, §5.5, §6. |
| G3 | **Recall loss hidden inside an F1 gain.** The collateral check opens pages by F1 loss. A page can lose a third of its content and stay inside the F1 threshold because precision rose. | §3.1: 3 of 17 dev pages losing more than 0.30 recall were not F1 losers. | **Gated**: `docs/36` §5.6 opens by recall drop too. |
| G4 | **Holdout decay.** Every holdout scoring is an adaptive query, and the overfit test's revert loop scores it several times per failed wave. After enough looks the holdout behaves like dev. | None yet; two looks so far. | **Gated**: looks are counted (`docs/36` §3 rule 5) and a sealed vault of 1,589 pages is scored only for milestone claims (`docs/36` §3, §8). |
| G5 | **Threshold accretion.** Each hill adds constants to `src/extract/dom.rs`. The fixture explains the mechanism but not the number, and the number is chosen on dev. | Not measured. | Open. §5.3 here. The line ceiling and subtraction passes limit code, not constants. |
| G6 | **Climbing the renormalised row.** The climb metric is not what ships. The 0.05 gap to the published row is a standing pull towards `html2text`'s dialect. | `docs/36` §2. | Managed: dialect changes are out of scope there. |
| G7 | **Correlated pages.** Pages from one host or template are not independent, so a per-page bootstrap could be too narrow. | §3.2: measured, and negligible on this dataset. | **Not adopted.** Revisit only for slices. |

## 2. What the benchmarks do not measure

Both benchmarks start from saved HTML and score text overlap on article-like pages.

| # | Dimension | Why it matters to an agent | Existing coverage |
| :-- | :--- | :--- | :--- |
| B1 | Acquisition: fetch success, render decision, challenge classification, latency | Most of what separates `pleb` from a parser library happens before extraction | Loopback integration tests; `bench/task_eval` live-pair panel (4 URLs) |
| B2 | Page types that are not articles: reference docs, API pages, issue threads, listings, changelogs | These are most of what agents read | SREP archetypes; WebMainBench's table and conversational slices are a weak proxy |
| B3 | Structure agents navigate by: link targets, code whitespace, heading hierarchy, list nesting | The ROUGE track runs with `--no-links --no-images`; n-grams do not see hierarchy | Fine track for code and tables only |
| B4 | Honesty about failure: does `pleb` flag a truncated or low-confidence extract | A flagged miss costs one retry; a silent miss costs a wrong answer | Typed refusals and completeness signals exist (`docs/10`, `docs/17`); no risk–coverage measurement |
| B5 | Hidden text | Extracting invisible content raises recall on some references and carries prompt-injection payloads | Ratchet fixtures only |
| B6 | Stability: same page twice, or a trivially perturbed DOM, gives the same output | Agents cache, diff and cite | None systematic. §5.2 here |
| B7 | Downstream utility: correct answers per token | The actual objective | `bench/task_eval`, SREP SEI |
| B8 | Drift: the dataset is a snapshot; markup conventions move | A static benchmark ages | Tier 2 live domain audit |

B4 is the one most worth turning into a number: sort pages by `pleb`'s own completeness signal and plot recall against coverage. If the signal ranks the §3.1 tail pages last, the tail is a reporting problem as much as an extraction one.

## 3. Measurements behind the gates

Dev split, 1,497 pages, strategy `pleb-article-md-renorm`, base `a0a1672`, candidate `1a3d497` (the A12 article-root change). Reproduce with `score.py compare … --split dev`.

### 3.1 Tail recall

| | `a0a1672` | `1a3d497` |
| :--- | ---: | ---: |
| F1 | 0.7010 | 0.7192 |
| Recall | 0.8405 | 0.8235 |
| Pages with recall < 0.50 | 134 | 152 |
| Pages with recall < 0.20 | 60 | 72 |

- 18 pages fell below 0.50 recall and none rose above it.
- The collateral check saw 111 pages gaining more than 0.10 F1 and 18 losing more than 0.10. Its limit is one fifth of the gainers, 22, so the commit passed.
- 17 pages lost more than 0.30 recall. 3 of them lost no more than 0.10 F1, so the collateral check never opened them.

A non-increasing count of low-recall pages would have rejected A12 as it landed and sent it back for the split-body recovery that is now H2's first step.

### 3.2 Host clustering

The 1,497 dev pages come from 1,343 hosts; 1,243 hosts contribute one page and the largest contributes 8. Hosts are compared by hostname with a leading `www.` removed, not by registrable domain, which slightly overstates the number of clusters.

| Resampling unit | ΔF1 | 95% interval |
| :--- | ---: | :--- |
| Page (as `compare` does) | +0.0182 | [+0.0147, +0.0216] |
| Host | +0.0182 | [+0.0145, +0.0220] |

The interval widens by about 9%. That does not justify a harness change or a new rule. It would matter for a slice dominated by a few sites, so check it again before gating on any slice under about 200 pages.

## 4. Gates adopted in `docs/36`

1. **Tail guard** (§2, §5.5, §6). The count of pages with recall below 0.50 on the climb metric must not rise on dev for a climb commit, and must not rise by more than 5 pages on holdout at a barrier.
2. **Recall drops are opened** (§5.6). Every dev page losing more than 0.30 recall is opened, whatever its F1 did.
3. **Holdout looks are counted** (§3 rule 5); past 20 its gains are reported as adaptive.
4. **Vault** (§3, §8). One fifth of the dataset was taken out of the holdout before the first wave and is scored only when a milestone is claimed. `score.py` refuses to score it without `--milestone-claim`.

`score.py report` and `compare` print the columns these need.

## 5. Automating the climb

Ordered by how much each adds per unit of Goodhart risk. The first two create evidence that no benchmark author defined, which is what makes the later ones safe to run.

### 5.1 Label-free references from the live web

- **Structured twins.** Where a page carries JSON-LD `articleBody`, a full-text feed entry or a print view, that text is a reference nobody annotated. `pleb` already negotiates these sources (`docs/03`); scoring DOM extraction against them is new.
- **Template induction.** Fetch several sibling pages from one site. Text that repeats across them is boilerplate by construction, and text unique to each is content.

Both give fresh pages on demand, so there is nothing to wear out (G4) and no annotator convention (G1). Both are biased towards sites that publish structured data or have regular templates, so they supplement the benchmarks and do not replace them. They need live fetches, so they run as an out-of-loop audit, never in `cargo test`.

### 5.2 Metamorphic tests

State invariants and generate cases, with no labels:

- Injecting a synthetic navigation block, cookie banner or related-links rail leaves the article output unchanged.
- Wrapping the body in extra neutral containers leaves it unchanged.
- Reordering sibling chrome around the body leaves it unchanged.
- Extracting twice gives identical bytes.

These run offline over the ratchet corpus with a property-testing crate and cover B6. A violation is a frontier fixture with the mechanism already named.

### 5.3 Parameterise, then tune

Move the numeric thresholds in `src/extract/dom.rs` into one struct with the current values as defaults. Then:

1. Run a sensitivity sweep on dev. A constant whose value does not move the score across a wide range is deleted or fixed at a round number.
2. Tune the rest with Bayesian optimisation or CMA-ES under cross-validation grouped by host, with the tail guard as a hard constraint.

This addresses G5 directly, and the sweep is useful even if no tuned value is ever adopted. The struct is internal; it is not a user-facing option.

### 5.4 A small learned node scorer

Replace hand-weighted root selection with a gradient-boosted tree or linear model over per-node features (text density, link density, depth, tag, sibling similarity), trained on dev labels plus §5.1 references, optionally distilled from a large-model extractor run offline. It ships as a static table compiled into the binary: deterministic, local, no runtime dependency, no telemetry.

This is the largest bet and the one most able to memorise a dataset. It should not start before §5.1 and §5.2 exist as independent checks, and it would need its own protocol: the fixture-explains-mechanism rule in `docs/36` §1 does not apply to learned weights as written.

### 5.5 Disagreement-driven fixture selection

Pick pages to study where `pleb`, Trafilatura and a model-based extractor disagree on live pages, instead of the worst pages on dev. This is active learning applied to the Pick step of `docs/36` §4 and keeps fixture discovery off the benchmark.

### 5.6 LLM-driven program search

An automated version of the current loop: a model proposes edits to an isolated scoring function, an evaluator scores them, and the best survive. It is the most powerful option and optimises whatever the evaluator rewards, so it inherits every risk in §1 at higher speed. It becomes reasonable once the evaluator includes §5.1 and §5.2 and the search space is the parameter struct from §5.3, not free-form edits to `dom.rs`.

## 6. Suggested order

1. Done here: tail guard, recall-drop opening, holdout look count, vault.
2. §5.2 metamorphic tests. Offline, no new data, and they harden H2 before it lands.
3. §2 B4 risk–coverage measurement on dev, from data already on disk plus `pleb`'s completeness signal.
4. §5.3 parameter struct and sensitivity sweep.
5. §5.1 as a Tier 2 live audit.
6. §5.4 or §5.6 only with their own protocol document.

## 7. Open questions

1. Whether 0.50 is the right floor for the tail guard. It was chosen as "the page has lost at least half its content"; §3.1 shows the same direction at 0.20.
2. §5.1 and §5.5 fetch live pages. The set of sites and the storage of fetched text need a decision before either runs.
