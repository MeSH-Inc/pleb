# WebMainBench harness

Scores `pleb extract` on [WebMainBench](https://github.com/opendatalab/WebMainBench) using the benchmark's own metric code. `score.py` only feeds pages to extractors and aggregates; it does not reimplement a metric. Results are recorded in `docs/35` §A13 and the climbing rules are in `docs/36`.

## Inputs (kept outside the repository)

| Input | Pin used for the recorded run |
| :--- | :--- |
| Dataset `opendatalab/WebMainBench` (Hugging Face, Apache-2.0) | revision `5da0972e`; `webmainbench.jsonl` sha256 `85765fe7…d78884` (7,809 pages), `WebMainBench_545.jsonl` sha256 `0efaa4b4…c537e` (545 pages) |
| `opendatalab/MinerU-HTML` checkout (ROUGE scorer, baseline extractors) | `4bdce7c` |
| `opendatalab/WebMainBench` checkout (fine-grained scorer) | `996a4fe` |
| Python 3.11 environment | `trafilatura==2.0.0`, `readability-lxml==0.8.4.1`, `magic-html==0.1.5`, `resiliparse`, `html2text`, `html_text`, `jieba`, `rouge_score`, `rouge`, `rapidfuzz`, `apted`, `markdown`, `beautifulsoup4`, `lxml`, `numpy<2`, `openai`, `python-dotenv`, `jsonlines`, `torch` (imported by the toolkit, unused) |

Never place the dataset, checkouts or result directories inside the working tree.

## Tracks

```bash
# ROUGE-5 F1 (about 10 minutes on 10 cores for the full set)
python score.py rouge --bench "$W/data/webmainbench.jsonl" --mineru-html "$SRC/MinerU-HTML" \
  --pleb-bin "$PLEB" --out "$W/run" \
  --strategies pleb-article-md,pleb-clean-md,pleb-article-md-renorm,trafilatura-html-md,readability-html-md,magichtml-html-md

# Fine-grained edit metrics, 545-page subset (about 10 minutes, single process)
python score.py fine --bench "$W/data/WebMainBench_545.jsonl" --webmainbench "$SRC/WebMainBench" \
  --pleb-bin "$PLEB" --out "$W/run" --strategies pleb-article-md,trafilatura,magic-html
```

Both accept `--split open|dev|holdout` and `--limit N`; the default is `open`. The commands above therefore score 6,220 and 434 pages. `--split vault` and `--split all` need `--milestone-claim` (`docs/36` §8).

```bash
python score.py report  "$W/run/rouge_pages.jsonl" --split dev
python score.py compare "$W/base/rouge_pages.jsonl" "$W/cand/rouge_pages.jsonl" --split dev --strategies pleb-article-md-renorm
```

`compare` requires the full split size and identical page IDs for every selected strategy on both arms. Duplicate rows invalidate a run. If the strategy sets differ, name the common strategies explicitly with `--strategies`. Use `report` for a limited smoke run.

The comparison reports paired ΔF1 with a bootstrap 95% interval (2,000 resamples, fixed seed), counts of F1 changes greater than 0.10, recall losses greater than 0.10 and both tail counts (recall below 0.50). On dev, `--worst N` includes all required reviews for every selected strategy even if N is smaller. Check F1 losses, recall losses and new tail entries against [36 §5](../../docs/36-webmainbench-hillclimb-protocol.md#5-acceptance-gate-for-a-climb-commit). Run the synthetic tests from the repository root with `python3 -B -m unittest discover -s bench/webmainbench`.

## pleb strategies

| Name | Invocation | Use |
| :--- | :--- | :--- |
| `pleb-article-md` | `extract --scope article --format markdown --no-links --no-images` | Headline number: direct output, same mode as the benchmark's `trafilatura-md` |
| `pleb-clean-md` | same with `--scope clean` | Default scope |
| `pleb-article-text`, `pleb-clean-text` | `--format text` | Plain-text mode |
| `pleb-article-md-renorm`, `pleb-clean-md-renorm` | Markdown re-rendered to HTML (`markdown` with `tables`, `fenced_code`) and passed through the benchmark's `html2text` wrapper | Diagnostic only: removes Markdown-dialect differences so the score reflects content selection |

`pleb extract --format html` returns the input document, not a pruned subtree, so pleb cannot run in the leaderboard's `Html+MD` mode. A non-zero exit scores as empty output.

## Calibration

Run at least `trafilatura-html-md`, `readability-html-md` and `magichtml-html-md` beside any pleb row. On the recorded run they reproduced the published full-set scores (0.6403 / 0.6543 / 0.7138 against 0.6402 / 0.6543 / 0.7138). A harness run whose baselines drift by more than 0.002 is invalid.

The fine track runs with `use_llm: False` because the published 545 leaderboard used an LLM to split formulas. `text_edit`, `code_edit`, `table_edit` and `table_TEDS` reproduce the published baseline values without it; `formula_edit` and therefore `overall` do not, and are comparable only between rows of the same run.

## Splits

Pages are bucketed by `b = sha256(track_id)[:8] % 5` (`docs/36` §3):

| Split | Buckets | Full set | 545 subset | Use |
| :--- | :--- | ---: | ---: | :--- |
| `dev` | 0 | 1,497 | 103 | May be opened and turned into sanitized fixtures |
| `holdout` | 1–3 | 4,723 | 331 | Scored at wave barriers, never read |
| `vault` | 4 | 1,589 | 111 | Scored only for a milestone claim, never read |
| `open` | 0–3 | 6,220 | 434 | Default: dev plus holdout |
| `all` | 0–4 | 7,809 | 545 | Includes the vault |

`--worst` is accepted on `--split dev` only.
