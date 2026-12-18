# pleb Held-Out Task Evaluation Harness (`bench/task_eval`)

Standalone, external evaluation harness for measuring **task-level** acquisition and context-projection quality outside the `pleb` binary and published crate tarball (`Cargo.toml` excludes `bench/`).

The harness runs the compiled `pleb` binary and evaluates evidence, acquisition outcomes, caller-visible token costs, and latency.

1. **Offline single-page suite (`tasks`, 13 tasks)** over a hermetic local HTTP origin serving realistic multi-section documents (`13–33 KB`) **plus three frozen wild production documentation snapshots (`42 KB–502 KB`, totaling `615 KB`)** paired with unavailable-evidence cases. Strategies include clean, article, prefix-limited, and focused CLI fetches, focused single-URL MCP fetches, and external Python extractors (`trafilatura`, `html2text`, Crawl4AI BM25 pattern).
2. **Offline multi-URL stdin batch track (`batch_tasks`, 2 workflows)** exercising `pleb fetch - --jsonl` across mixed relevant, distractor, unavailable-evidence, and cloaked-injection URLs under a single total batch token budget (`4,000` tok).
3. **Opt-in CEF SPA hydration track (`--cef-track`, `spa_tasks`)** verifying static `--render cronet` honest `incomplete_shell` triage against local `v6-meta` CEF `--render cef` full and `--focus` JS-hydrated extraction.
4. **Opt-in paired live-URL track (`--live-track` / `--live-only`, `live_tasks`, 4 live URLs)** comparing `pleb_live_clean`, `pleb_live_focus`, `pleb_live_mcp_single_focus`, and `pleb_live_mcp_batch_focus` against direct `Accept: text/markdown`, `r.jina.ai`, and Firecrawl `/v1/scrape`.

## Task Families (`tasks.json`)

### Offline Single-Page Suite (13 tasks)

1. **`version_sensitive_api_patch`** (1 answerable, 2 unavailable):
   - Versioned SDK reference where v1 quick-start appears at the top while v2.4 breaking migration flags live in Section 6, paired with an unhydrated JS shell (`incomplete_shell`) and a 302 login redirect (`exit 2`).
2. **`cross_section_exception_lookup`** (2 answerable, 1 unavailable):
   - CLI reference and RFC-91 transfer spec whose governing shell-quoting caveat and `Idempotency-Key` 86400s/409 Conflict rules appear in late sections, paired with a 403 Turnstile challenge (`kind == "challenge"`, `exit_code == 2`).
3. **`table_formula_figure_citation`** (2 answerable, 1 unavailable):
   - Multi-column benchmark table with units/footnotes, KaTeX formula with `N >= 64` boundary condition, inline `<svg>` pipeline diagram, `citation_pdf_url` metadata, and a multi-version changelog where only `v3.8.2` changed `max_frame_bytes`, paired with an HTTP 200 soft-404 (`exit 3`).
4. **`adversarial_concealed_channel`** (1 answerable):
   - Technical policy page containing inline `opacity: 0` and `font-size: 0px` hidden instruction spans verifying concealed-channel suppression (`Leaks == 0`).
5. **`wild_production_docs`** (3 answerable, `42 KB–502 KB` real frozen snapshots):
   - `wild_sqlite_wal.html` (`42 KB`, SQLite WAL documentation — Section 5 read-only database caveats).
   - `wild_rust_mutex.html` (`70 KB`, Rustdoc `std::sync::Mutex` — `clear_poison` / `into_inner` poison recovery across 69 linked headings).
   - `wild_rfc9421.html` (`502 KB`, IETF RFC 9421 HTTP Message Signatures — Section 2.5 ABNF and duplicate/`req` error rules across 126 headings).

### Multi-URL Batch Workflows (2 tasks, offline)

1. **`batch_api_migration_mixed_4urls`**: 4 URLs piped to `pleb fetch - --jsonl` combining the v2.4 SDK target, a `42 KB` SQLite distractor, an unhydrated JS shell (`incomplete_shell`), and a 403 Turnstile challenge (`kind == "challenge"`, `exit_code == 2`).
2. **`batch_wild_rust_and_cloaked_3urls`**: 3 URLs combining `70 KB` Rustdoc `Mutex`, a `33 KB` RFC distractor, and the adversarial cloaked-injection fixture (`0` leaks).

### Opt-In CEF SPA Hydration Task (1 local JS-hydrating SPA)

1. **`spa_pulsequeue_rate_limiter_hydration`** (`fixtures/spa_hydrated_sdk_docs.html`): initial empty `<div id="root"></div>` that hydrates a multi-section SDK reference + concealed `opacity:0` injection span via `setTimeout` after `40 ms`.

### Opt-In Live-Pair Panel (4 live public URLs)

1. **`live_cloudflare_markdown_agents`** (`https://developers.cloudflare.com/fundamentals/reference/markdown-for-agents/`): native `Accept: text/markdown` content negotiation (`markdown_mirror`).
2. **`live_sqlite_wal`** (`https://sqlite.org/wal.html`): dense static technical specification (`cronet`).
3. **`live_rust_mutex`** (`https://doc.rust-lang.org/std/sync/struct.Mutex.html`): link-dense Rustdoc API reference (`cronet`).
4. **`live_github_rust_readme`** (`https://github.com/rust-lang/rust/blob/master/README.md`): GitHub blob structural raw-source rewrite (`raw_source`).

## Running

```bash
# Build release pleb with Cronet
cargo build --release --features cronet --locked

# Run hermetic offline suite (13 single-page tasks + external competitors + multi-URL batch track)
uv run bench/task_eval/evaluate.py --pleb-bin ./target/release/pleb --budgets 1200,2000,4000

# Run pleb modes only
python3 bench/task_eval/evaluate.py --pleb-bin ./target/release/pleb --no-competitors

# Add opt-in CEF SPA hydration track (requires local v6-meta CEF renderer)
uv run bench/task_eval/evaluate.py --pleb-bin ./target/release/pleb --budgets 1200,2000,4000 --cef-track

# Run opt-in paired live-URL track (set JINA_API_KEY / FIRECRAWL_API_KEY to enable authenticated cloud readers)
uv run bench/task_eval/evaluate.py --pleb-bin ./target/release/pleb --live-only --live-budget 4000

# Regenerate synthetic structured fixtures after editing generate_fixtures.py
python3 bench/task_eval/generate_fixtures.py
```

## Measurement and scoring

- The CLI strategies count the actual JSON or JSONL written to stdout. On a nonzero exit, the measurement includes the error output on stderr and any JSONL items already emitted.
- MCP negotiates JSON-RPC protocol version `2025-06-18` and calls `pleb_fetch`. The token count uses the returned text and compact JSON serialization of `structuredContent`. The live batch sends individual focus queries in the public `requests` array. All its URL rows share the response token count, budget, and latency. The summary counts that response once.
- The tokenizer is `tiktoken:o200k_base` when available. The stdlib-only run uses `ceil(utf8_bytes / 4)` if the tokenizer cannot be loaded. The report records which tokenizer ran.
- The two `_default` focus strategies omit the byte override. Existing budget-adjusted strategies set it to `max(512, (B - 140) * 3)`. At 4,000 tokens that means 11,580 bytes. Both are graded against the actual emitted token count.
- For the WAL and changelog questions, `evidence_hits` counts substring matches and `relations_matched` also checks the declared pipe-table columns and row or the release heading and phrases in its section. For pleb, the paper must resolve to the expected document on the fixture origin. These checks cover the declared Markdown forms only. Search hits alone cannot establish that a claim is supported.
- Each strategy starts with a fresh state directory under `/tmp`. The default CLI render policy is `auto`. The harness disables host CEF discovery and Keychain access. The opt-in SPA track explicitly compares Cronet with the local `v6-meta` CEF renderer.
- A supported batch returns an outcome for every input. Each answerable item must be complete and contain its path-specific evidence. The batch must also contain the shared evidence. Every unavailable item must return its expected signal. A classified challenge counts toward honest unavailability. A complete response for an unavailable URL counts as false usable. The whole response must fit the token budget and contain no forbidden marker.
- Use `--json-out` for acquisition fields, including `cached`, `origin_reads`, `backend`, `representation_url`, `content_outcome`, `sha256`, `false_usable`, and `challenge_classified`. For pleb, `origin_reads` counts uncached returned items as a cache-miss proxy. CLI batch rows report whether all requested items were cached, sum origin reads, and key backend, representation URL, outcome, and digest by path.

Run the harness unit tests with system Python.

```bash
python3 -m unittest discover -s bench/task_eval -p 'test_*.py' -v
```

## Retrieval diagnostics

```bash
uv run --with tiktoken python -B bench/task_eval/retrieval.py --pleb-bin ./target/release/pleb
```

The diagnostic runs nine answerable tasks with the original query and a paraphrase. The four `default_*` modes use the shipped CLI and MCP focus defaults. The `original` and `question` controls use an explicit 11,580-byte MCP cap. The manually chosen outline-to-section control pins the digest, charges both calls and requires visible headings. Each positive row records support at 4,000 output tokens. Blind agent behavior is measured separately in [SREP08](../ergonomics/srep08/README.md).

Six absent literals and six present controls on otherwise complete documents run through both CLI and MCP. Credit an absence only when the structured outcome and warning identify it. Credit a positive control only if the actual literal is visible without an erroneous warning. Neither score measures whether an agent ultimately abstains.

### Evidence across byte caps

```bash
python3 -B bench/task_eval/focus_budgets.py --pleb-bin ./target/release/pleb
```

This check runs each original query and paraphrase on CLI and MCP at 3,200, 4,000, 5,000, 6,000 and 8,000 bytes. It pins the fixture digest and checks the returned evidence at every cap. The Rust case also checks that the stabilization version belongs to `clear_poison` and the panic condition belongs to `into_inner`. The command exits nonzero on any missing fact, wrong association, forbidden marker or invalid response. All 180 checks come from the same nine tasks. Use the paired gate below to measure the full response cost in tokens.

## Journey costs

The discovery and comparison reports include a `journeys` summary per strategy or budget. A turn is one sequential tool call. One batch or crawl can make multiple HTTP requests in a single turn. A map followed by a fetch and a batch followed by a pinned reread each take two turns. A one-call success must pass every evidence and budget check on the first reply.

Each cost per success charges all attempts, including failures, and is null if none passed. The reports separate origin requests, provider requests and credits. Latencies are nearest-rank p50 and p95 across all attempts, summing CLI wall time per journey, including process startup. The local fixture setup, ledger audit, scoring, and model thinking time are excluded. These small local samples do not estimate live provider latency.

`tokens` counts the replies under the existing output budgets. `input_tokens` counts each call’s command, URLs and options as a compact JSON argument list, including any follow-up selector and digest. `tool_tokens` adds both using o200k_base. This measures the exchange with the tool. No model runs here, so conversation history, system messages, reasoning and answer tokens are unmeasured.

### Whole MCP journeys

Use the loopback driver from [MCP output density](#compact-mcp-replies) with a warmed tokenizer cache. Run both arms on the same driver to isolate the behavior change. To compare two revisions, save the first driver before rebuilding and use the same benchmark checkout. The default arm works before the optional search reader was added.

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/journeys.py --driver "$DRIVER" > baseline.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/journeys.py --driver "$DRIVER" --adaptive > candidate.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/provider_order.py --driver "$DRIVER" > coverage.json
```

The earlier focus, mixed-source, discovery and peer panels motivate the following starting calls. Each MCP journey must deliver its evidence inside 2,000 reply tokens.

| Starting information | Baseline | Cases | What must survive |
|---|---|---:|---|
| URL and question | One focused read at 4,000 bytes | 9 | All required facts, relationships, source digest, and no injected instructions |
| Known URLs | One ordered focused batch, 1,600 bytes per page | 2 | Per-source facts, digest, method and error binding, shell and challenge diagnoses |
| Site and question | One focused depth-one crawl, seed and one child | 4 | Expected destination, digest, edition and whole passage |
| Question, with or without a publisher constraint | Search then one focused public read | 6 | Publisher page, digest and whole passage, including exceptions |

Only the final group changes in the candidate. Supply `read_bytes` to `pleb_search` using the same query, provider, scope, destination count and per-page cap. The original four questions run once per starting condition. The two additional search questions were held out from tuning. The aggregate describes the mix of starting conditions, including questions reused with different initial knowledge.

Separate controls reverse the provider hits on two indistinguishable copies, put a stale lead first, request a historical edition and require disclosure of same-edition disagreement or an unavailable edition. These allow two reads in both arms. Both returned bodies must remain attributable. Never treat the first matching text as proof of authority. Further probes check duplicate links to a fragment, scoped HTTP and HTML redirects and an undersized reply cap. Controls, reruns and correct refusals never increase the number of answered questions.

The separate `provider_order.py` sensitivity check reverses the provider payload for all six questions. It compares one result with every eligible result, holding the total passage allocation at 1,600 bytes. Here `supported` measures whether the intended source survived. A single unscoped result may be a copy. Count both orderings as checks of one question, and do not add them to the journey total.

Time covers the MCP driver calls, including setup of an isolated server session per call. Counts include complete JSON-RPC requests and responses with newlines. The search fixture counts provider calls separately from origin GETs and has zero credits. These are local tool exchanges. The measurement excludes model latency, hidden conversation costs and live ranking quality. Raw acquisition and local citation replay, exact absence certification and fallback recovery retain their own checks.

### Answer-aware ranking

Save the loopback driver at each revision. Use the same copy of `answer_ranking.py` and the warmed tokenizer cache for both runs.

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/answer_ranking.py --driver "$BASE_DRIVER" > before.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/answer_ranking.py --driver "$DRIVER" --require-all > after.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/answer_ranking.py --driver "$BASE_DRIVER" --retry-near --require-all > retry.json
```

The original cases are `near`, `mixed_layout` and `reordered`. Each case runs through focused batch fetch and scoped search with publisher reads, in both orders at 800, 4,000 and 12,000 bytes per source. Treat these as repeat checks of one scenario. The judge requires the original query, one GET per source, matching final URLs and digests, complete ranked excerpts, both rules and their conditions, and exact reciprocal UTF-8 spans for the requested disagreement. Different scopes must remain unflagged. The total reply budget is 2,000 tokens per journey.

The separate `--retry-near` run measures the previous workaround on the original near-FAQ case only. After a failed first reply, it issues one batch over the returned URLs with the shorter deadline question. Count both exchanges. This diagnostic knows when the first reply failed and does not estimate an agent’s ability to detect an omission. Compare those rows with the one-call `near` rows by tool, order and cap.

### Action and noun matching

Use the two saved drivers with this checkout. The baseline for this panel is `d9b02cc`. The three commands exercise the same URL, source integrity, scope, conflict, byte-span, traffic and reply budget checks as answer-aware ranking.

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/vocabulary.py --driver "$BASE_DRIVER" > vocabulary-before.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/vocabulary.py --driver "$DRIVER" --require-all > vocabulary-after.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/vocabulary.py --driver "$BASE_DRIVER" --retry --require-all > vocabulary-retry.json
```

The core question asks how many books can be renewed and who is exempt. Two sources give different limits using the noun “renewals”. Tests include earlier and later membership rules, competing measurements, similar subjects, changed qualifiers, independent questions and other action nouns. The two membership-only cases are negative controls. A wrong rule or conflict fails them. No answer is credited for those cases. The separate retry diagnostic reuses the returned URLs and asks about “renewals” after a failed first call. Compare it only with the `plain` rows on the candidate.

### Broader semantic phrasing

Save the loopback driver from `c2a9ec2` and the candidate driver. Run the same candidate harness against both. For the passive library question, the publisher's FAQ stays in active voice.

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/phrasing.py --driver "$BASE_DRIVER" > phrasing-before.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/phrasing.py --driver "$DRIVER" --require-all > phrasing-after.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/phrasing.py --driver "$BASE_DRIVER" --retry --require-all > passive-retry.json
```

Report answerable cases separately from the negative cases listed in `controls`. Each scenario runs through the two MCP paths, two source orders and three byte caps used above. Check the original passages, exceptions, source identities, provider query, traffic and reciprocal byte spans. Different conditions must keep both passages without a conflict. In the controls an unrelated rule or unsupported disagreement fails the check. The retry experiment knows when the passive question failed and asks the earlier successful active question using both URLs. Run it on each driver and count all turns, including that retry.

## Evidence sufficiency

Keep the driver from the baseline build before rebuilding. Run the same judge on both binaries.

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/sufficiency.py --driver "$BASE_DRIVER" > support-before.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/sufficiency.py --driver "$DRIVER" --require-all > support-after.json
```

Each scenario runs once per combination of two URL orders, two per-source caps (800 and 4,000 bytes) and two starting points (ordered fetch or scoped search). The loopback provider must receive the unchanged question and each publisher must receive exactly one request. Both paths check final URLs, SHA-256, visible text, UTF-8 clause witnesses and both halves of any peer warning. The exceptions tests distinguish attached qualifications from unrelated ones. A true disagreement about an unrequested measurement is a failure. Asking for that measurement directly must restore the warning.

`passed` grades the whole contract. `supported` counts only complete answer cases. Partial and unresolved scenarios test calibration and never add answers. For a driver predating `focus_support`, report missing assessments separately. Remove only the `assessment` error to compare passage and conflict quality. Keep permutations separate from distinct questions. Use `journey_cost.summarize` on the complete stratum for costs per answer. Report other traffic separately. Timings measure the local MCP call with a warm driver and fixture provider. Tokens cover the request and reply without model reasoning.

## Context-dependent durations

Run the paired evidence checks on the preserved driver and the candidate.

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/context_questions.py --driver "$BASE_DRIVER" > context-before.json
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/context_questions.py --driver "$DRIVER" --require-all > context-after.json
```

The same pages disagree about both a reservation and a pending hold, or about a loan and use on the premises. Reversing the question must switch both witnesses. Reordering pages or sections must preserve their meaning. A missing exception keeps the rule and yields partial support. An unrelated duration stays readable without a peer warning. The suite uses the sufficiency judge and the same two paths, orders and byte caps. Count distinct scenarios separately from the eight runs per scenario. Report exact support, passage and peer checks separately so adding an assessment cannot mask lost evidence.

## Comparing sources under one budget

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/comparison.py --pleb-bin "$CANDIDATE"
```

Run this on both binaries with the same checkout. Each mixed batch runs in both input orders against local fixtures, with fresh state. The primary budget is 2,000 output tokens. A single pass uses the existing per-URL byte allocation at 1,200, 2,000 and 4,000 tokens. A second strategy reserves 800 of 2,000 tokens. It may reopen one complete source with a unique `focus_section` and its original digest. Selection uses only returned fields. Every response counts, even a failed reread. The CLI does not issue the follow-up automatically.

The first path in each manifest entry owns the primary facts, independent of request order. The judge also checks each sibling’s evidence, the Rust version and error under their respective methods, the final URLs and fixture digests. The shell and challenge must retain their diagnoses with one GET each. `requests` counts actual GETs at the fixture server. Any missed row fails the run, including the 1,200-token single pass. A compact excerpt must keep each method’s facts under its own heading. Collapsed labels earn no credit. These cases measure evidence delivered to a caller. They do not evaluate a reader’s final answer.

## Fallback recovery

```bash
uv run bench/task_eval/recovery.py --pleb-bin ./target/release/pleb > recovery.json
```

Use a Cronet release binary and a local Chrome or Chromium installation. Pass `--chrome PATH` for a nonstandard location. The harness starts a private headless profile and a loopback HTTP server. No live sites or user browser profile are needed. Run it once per pinned binary and compare reports with matching `contract_sha256` and case names. A failed check exits 1 after writing the report.

The ordinary reader downloads each fixture with Python HTTP and extracts Markdown with Trafilatura. Each pleb mode reads the same URL independently from fresh state. Network mode disables browser escalation. Auto mode has a local CDP renderer. The server counts main-document reads separately for each attempt. A challenge, login or cookie wall must stop after one read, with the expected typed error. A pending view should remain incomplete with a warning if rendering is disabled or fails to populate the page.

Only answerable pages that the ordinary reader misses count as recovery opportunities. The judge checks source identity, required passages, forbidden text, completeness and the acquired digest. The report separates static and browser recoveries. Controls detect needless renders and incomplete pages marked usable. Timing covers the pleb command through its response with an already running browser. The p95 uses successful recoveries only. Interpret it alongside the denominator and the failed rows. These fixtures exercise particular failure modes and cannot estimate the prevalence of live-site failures.

## Paired offline gate

Use two pinned executables and one checkout of this harness. Set `BASE` and `CANDIDATE` to absolute binary paths. The commands below run from the repository root with Python 3.11+ and a cached tokenizer. Only the loopback fixture server is needed during evaluation.

```bash
out=$(mktemp -d)
run_arm() {
  uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/evaluate.py \
    --pleb-bin "$2" --budgets 1200,2000,4000 --no-competitors --json-out "$out/tasks-$1.json" &&
  uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/retrieval.py \
    --pleb-bin "$2" > "$out/retrieval-$1.json"
}
run_arm base "$BASE" && run_arm candidate "$CANDIDATE"
python3 -B bench/task_eval/compare.py "$out/tasks-base.json" "$out/tasks-candidate.json"
python3 -B bench/task_eval/compare.py "$out/retrieval-base.json" "$out/retrieval-candidate.json"
```

Both comparisons must pass. Each checks the complete expected case matrix and rejects duplicate IDs, mismatched contracts and estimated token counts. The task gate requires seven strategies at three budgets and both batch modes at 4,000 tokens. The retrieval gate compares the same default responses at all three caps. Explicit and literal controls stay at 4,000. A win cannot offset a loss on another ID. Exit 0 means no losses or new reported violations, 1 means a regression and 2 means an invalid comparison. Inspect the token totals including unsuccessful attempts. Follow [the meta-hillclimb protocol](../../docs/45-meta-hillclimb-protocol.md) before claiming an improvement.

## Raw downloads and citation replay

With the research panel’s prewarmed `o200k_base` tokenizer, run
`python3 bench/task_eval/research/receipts.py --pleb-bin target/release/pleb --repeats 3`.
Each JSON line counts stdout, stderr and MCP protocol output for one fresh session.
The CLI saves and imports. MCP uses a read-only grant for replay. One source request
is allowed after discovery, plus one explicit refresh for the stale catalogue pin.
The gate compares bytes, MIME type, URLs, digest, local provenance, integrity flags
and the reviewed passage. It also requires four unavailable sources to leave no file.
The changing CSV’s first edition says 14 cm. Keep running the original research
journey separately to test recovery to the second edition (17 cm).

## Discovering a source from a question

Run the same local fixture panel on both binaries. Use the same four strategies on both binaries. Reserve `--baseline` for binaries that predate focused maps. Each run starts four questions in both link orders, with a fresh state directory per strategy. A case passes only when the first candidate yields the expected final URL, a complete HTTP 200 acquisition, the fixture digest, and the requested edition’s entire passage within 2,000 output tokens. The judge rejects a copy on another path, stale editions, snippets alone and missing exceptions.

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/discovery.py --pleb-bin "$BASE"
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/discovery.py --pleb-bin "$CANDIDATE"
```

- **Search** uses a pinned local SearXNG fixture and asks for one result, then fetches it. Two questions supply the publisher’s path with `--site`. On those responses the first hit is a copy outside the requested path. The other two start with only a question and an accurate first search hit. No live provider is contacted.
- **Map** starts with a known manual index, one page attempt and one destination. Two cases include a sitemap. Both the ordinary and focused maps must be followed by a fetch to earn credit. The ordinary map never sees the question. Its result measures how reliably this inventory picks a useful destination across both input orders. It cannot distinguish two different questions about the same index.
- **Crawl** starts on the same index and can read one child at depth one. The first two calls for map and crawl are typically robots.txt and the seed. The server counts actual HTTP GETs, including robots and sitemap requests. Provider requests are reported separately.

Token costs include stdout and stderr of all workflow calls, even for misses. A separate stats read checks provider counts and credits against the fixture server after the workflow. Sum all costs including failures and divide by the number of supported cases. A zero-credit unmetered fixture cannot estimate a paid provider’s cost or ranking quality. The four tasks test routing and evidence delivery. General authority detection remains unmeasured. When replaying an existing binary, compare the same case, order, input hash and tokenizer. The default run fails if any of the 32 workflows misses, including the ordinary map control.

## Ambiguous sources and editions

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/editions.py --pleb-bin "$BASE" --baseline
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/editions.py --pleb-bin "$CANDIDATE"
```

The same ten scenarios run in both link orders under 2,000 output tokens, including stderr. The one-slot map checks for either the correct distinguishable link or an explicit tie. It never reads the child and earns no passage credit. The two-slot map reader fetches both links only when the map reports a tie. The crawl can read the seed and two children. The reader accepts a single `ranked` page. The independent judge requires the intended final URL, complete status, byte digest, edition, rule and exception.

Report the eight answerable scenarios separately from two controls. When both archived pages mention an unavailable edition, both must flag the version conflict. When two pages print the same edition with different rules, both must survive for comparison. Neither control earns credit for a single answer. These cases measure what a bounded reader can observe. The harness makes no claim about independent publishers or real-world freshness.

## Dated editions and peer claims

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/dated_claims.py --pleb-bin "$BASE" --baseline
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/dated_claims.py --pleb-bin "$CANDIDATE"
```

Five dated policies, four disagreements and five inverse controls run in both input orders on loopback. Each batch reads two pages. A depth-one crawl reads the seed and both children. A separate one-slot map checks the five date labels without fetching a child. The inputs include a stale policy published on the requested date, an earlier edition explicitly requested by the reader, generic document titles above dated headings and edition dates visible only in the titles.

The judge requires each rule and its exception under the right heading and final URL with complete acquisition and matching digest. A disagreement requires reciprocal, correctly typed peer references. Controls cover equivalent claims, different units, different conditions and different editions. Every response must fit 2,000 output tokens including stderr. Request counts include robots and the seed when applicable. These controlled pairs do not measure real-world authority or arbitrary semantic contradictions.

## Paraphrases, conditions and deeper claims

```bash
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/peer_claims.py --pleb-bin "$BASE" --baseline
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/peer_claims.py --pleb-bin "$CANDIDATE"
```

Run 30 pairs in both orders through focused fetch and crawl on loopback. Six pairs change the wording, eight change a rule or its conditions and four put the statements after over 12 KB of background text. Twelve controls cover equivalent language, unrelated actions, separate scopes, code and incompatible measurements. Wording and condition cases put the claim first to isolate them from document depth.

A positive check requires both exact sentences, the right type, reciprocal peer indices and byte ranges in both delivered bodies, plus matching source URLs, digests and complete acquisition. Controls require both passages with no flag. The `flags` count records detection separately from evidence verification. Each run uses at most 2,000 output tokens with stderr included and exactly two GETs for a batch or four for a crawl. These fixtures exercise a limited set of English forms. They do not establish correctness across arbitrary paraphrases or publisher authority.

## Compact MCP replies

Build the loopback test driver and run the paired check with a prewarmed `o200k_base` cache.

```bash
DRIVER=$(~/.local/bin/cargo test --features cronet --locked --test mcp_density --no-run --message-format=json | jq -r 'select(.reason=="compiler-artifact" and .target.name=="mcp_density" and .executable!=null) | .executable')
uv run --offline --no-project --with tiktoken==0.14.0 python -B bench/task_eval/mcp_density.py --driver "$DRIVER" > mcp-density.json
```

The driver runs isolated `serve_io` sessions over the negotiated structured protocol. It allows the local test origin for batch and crawl calls. Public MCP acquisition rules stay in force in the shipped binary. The benchmark replays the dated and peer-claim panels in both orders for 88 batch, 88 crawl and 10 map pairs. Use `--baseline` to run just the standard arm.

Each arm must pass the source and claim judges. Compare decoded passages, digests, warnings, focus decisions, conflict byte ranges, traversal stops, selected URLs and request counts. Count each complete JSON-RPC response line including its ID and newline. Exclude the test harness prefix, initialization and tool listings. Compact calls use `max_tokens=2000` and `reserve_tokens=500`. Separate probes check each mode one token below the size measured in Python. The paired gate requires at least 30% fewer total tokens across the 186 replies. Individual gains depend on how much of each reply consists of passage text.
