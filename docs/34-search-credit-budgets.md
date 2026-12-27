# 34 — Firecrawl Search and Credit-Aware Provider Routing

Status: implemented on `main` (2026-12-13).

## 1. Problem

`pleb search --provider auto` walks a fixed intent order (`auto_candidate_order`) and learns a
provider's quota is gone only when it answers HTTP 402/432/433, after which the provider sits in
a 24 h cooldown. Free allowances (Brave's monthly credit, Tavily's 1,000 credits/month,
Firecrawl's 1,000 credits/month) are therefore spent in intent order until each one fails,
and the most useful provider for a query class is often drained in the first days of a cycle.
The `month_requests` counter in `search-state.json` is recorded but never consulted.

## 2. Scope

1. **Firecrawl** becomes the seventh concrete provider (`firecrawl`, `FIRECRAWL_API_KEY`).
2. **Budget snapshots**: per-provider remaining credits, limit, cycle bounds, source and
   observation time, kept in `search-state.json`.
3. **User budgets**: declared allowances for providers that do not report usage, kept in
   `<state_dir>/search-budgets.json` (configuration; survives `pleb session clear`).
4. **Credit-aware ranking** under a `--budget <balanced|free-only|ignore>` policy for `auto`
   and `federated`. Explicit `--provider X` is never re-routed. `--budget` is a CLI-only flag:
   the frozen `< 9,216 B` MCP `tools/list` cap (STABILITY.md) has no room for another
   `pleb_search` property, so MCP searches and CLI searches without `--budget` follow the
   policy saved with `pleb auth budget --policy`, else `balanced`.
5. **Visibility**: `pleb auth budget`, and a `budget` object in `pleb auth status --json`,
   `pleb status --json` and `pleb_status`.

Out of scope: Firecrawl scraping (pleb fetches and extracts itself; search requests never send
`scrapeOptions`), billing actions, and any automatic purchase or plan change.

## 3. Firecrawl provider

- `POST https://api.firecrawl.dev/v2/search`, `Authorization: Bearer <key>`.
- Body: `{"query", "limit", "sources":[{"type":"web","tbs"?}], "enrichment": false}`.
  `--freshness` maps to `tbs` `qdr:d|w|m|y` (same values as Serper). `--site` is carried as the
  `site:` operator already in the effective query (Firecrawl supports it).
- Response: `data.web[] {url, title, description}`; a legacy `data[]` array is also accepted.
- Cost: 2 credits per 10 results (free plan: 1,000 credits/month ≈ 500 searches).
- Intent placement (general-purpose Google-style index without extra snippets):
  - semantic: `exa → tavily → firecrawl → brave → serper → searxng → duckduckgo`
  - exact / lexical needle: `searxng → serper → brave → firecrawl → tavily → exa → duckduckgo`
  - `--extra-snippets`: `brave → tavily → exa → serper → firecrawl → searxng → duckduckgo`
  - general: `searxng → brave → serper → firecrawl → tavily → exa → duckduckgo`
  - federated preference: `brave, serper, exa, tavily, firecrawl, searxng` (Brave-burst variant
    moves Brave last).

## 4. Budget sources

| Provider | Source | Refresh |
|---|---|---|
| brave | `X-RateLimit-Limit` / `X-RateLimit-Remaining` / `X-RateLimit-Reset` (second value = month) on every response | passive, free; a monthly limit of `0` (metered plans, observed live 2026-12-13) means uncapped and drops the snapshot |
| tavily | `GET https://api.tavily.com/usage` → `account.plan_usage` / `account.plan_limit` (fallback `key.usage` / `key.limit`) | usage endpoint, TTL 1 h |
| firecrawl | `GET https://api.firecrawl.dev/v2/team/credit-usage` → `remainingCredits`, `planCredits`, `billingPeriodStart/End` | usage endpoint, TTL 1 h |
| serper, exa | user budget (`pleb auth budget <p> --monthly N` or `--once N`), decremented locally; without one, a built-in free-tier default | local |
| searxng, duckduckgo | unmetered | — |

- Firecrawl can return fractional seconds on both [billing period dates](https://docs.firecrawl.dev/api-reference/endpoint/credit-usage).
  For a dated report, the whole second in which pleb observed the balance must fall inside the
  period. The ledger includes every second that could overlap the period. For example, an end
  at `06:10:37.523Z` keeps existing reservations through `06:10:37Z` and reports `06:10:38Z`
  as the first second certainly outside the period. The ledger stores whole seconds, so during
  the final second an older report can limit spending but cannot by itself authorize free-only
  use. An unresolved request started in that second stays reserved until settlement or a later
  report establishes its period. A confirmed quantity leaves the billing designation unchanged.
- Every successful dispatch decrements the snapshot by the provider's estimated cost
  (Brave 1; Tavily 1 basic / 2 advanced; Serper 1, 2 when `num > 10`; Firecrawl
  `2 × ceil(limit/10)`; Exa 1 request). A reported observation from the same response
  replaces the estimate instead.
- Usage endpoints are refreshed concurrently with the search request; the refresh never delays
  routing of the current request beyond the search itself and is bounded by `min(timeout, 5 s)`.
  A search waits at most 750 ms for a refresh once it has its own answer.
- Each key has its own schedule. An endpoint that answered, even with an error, is asked again
  after the TTL. One that could not be reached or gave no answer in time is asked again after
  5 minutes. A new key is asked about at once. Each result is stored as it arrives, and only a
  report changes the stored key, budget or cooldown.
- An HTTP 402/432/433 marks the snapshot exhausted (remaining 0) in addition to the existing
  cooldown, and forces a refresh on the next search. A refresh that was already running does not
  count. Repeats of the same error force nothing.
- Snapshots carry a key fingerprint; a rotated key invalidates the snapshot. The entry holds one
  snapshot, so two processes whose keys both get reports ask again each time the key changes.
- When a snapshot's cycle end has passed, the snapshot is treated as unknown until refreshed
  (reported providers) or reset to the declared allowance (user monthly budgets, UTC month).

## 5. Standing and ranking

Each candidate gets a `BudgetStanding`:

- `unmetered` — searxng, duckduckgo.
- `on_pace` — known remaining ≥ cost, and for cyclic allowances
  `remaining/limit ≥ time_left/cycle_len − 0.15`.
- `unknown` — metered, no current snapshot or user budget.
- `conserve` — known remaining ≥ cost but over pace, a one-time (`--once`) pool, or a budget
  declared `--paid`.
- `exhausted` — known remaining < cost.

Policies (`--budget`, else the saved policy, else `balanced`):

- A snapshot without cycle bounds (Tavily `/usage` reports none, and bills from the signup date
  rather than the UTC month) is not paced: it stays `on_pace` until its remaining credits fall
  below the query cost.
- Built-in defaults when nothing is declared (`source: default`): Serper's free credits are a
  one-time signup pool of unknown remaining size, so Serper is `conserve`. Exa grants $10 of
  credits each month (reset on the 1st, not carried over); pleb's `lite` search with highlights
  for up to 10 results bills $4 per 1,000 requests ($7 for `auto`), so the default is a monthly
  allowance of 2,500 requests (1,428 under `PLEB_EXA_SEARCH_TYPE=auto`), spent down locally. A default ranks as `unknown` while on pace (a guess never moves
  a provider ahead of the intent order) and as `conserve`/`exhausted` once local spend runs
  ahead. `free-only` needs a known balance, so it refuses an undeclared Serper. Exa's one-time onboarding bonus and promo-code credits
  are not counted; declare the real balance with `pleb auth budget exa`, which replaces the
  default (and `--clear` restores it).
- `balanced`: skip `exhausted`; keep intent order among `unmetered | on_pace`, then `unknown`,
  then `conserve`, each in intent order; DuckDuckGo stays last. Credits pleb can see go before
  credits it cannot (a metered Brave plan, a key not yet refreshed), so a free
  allowance is not left idle while an unseen balance is billed.
- `free-only`: dispatch only `unmetered` providers and free (`!paid`) providers with a known
  remaining ≥ cost; `conserve` free pools still follow `on_pace` ones. DuckDuckGo stays last.
- `ignore`: legacy fixed intent order; snapshots are still recorded.

Exhausted or policy-excluded providers appear in `fallback_from` and the all-failed error as
`skipped (budget exhausted …)` / `skipped (budget policy …)`, never as silent omissions.

## 6. CLI / MCP contract

```bash
pleb search "<query>" --budget free-only
pleb auth budget                      # refresh reporting providers, print all budgets
pleb auth budget --policy free-only   # default for MCP and flagless CLI searches
pleb auth budget serper --once 2500   # one-time credit pool
pleb auth budget exa --monthly 1000   # monthly allowance, resets each UTC month
pleb auth budget tavily --paid        # mark credits as paid (free-only skips them)
pleb auth budget serper --clear       # remove the declaration
```

`SearchProviderStatus.budget` (omitted when nothing is known):
`{remaining, limit, cycle_end_epoch_secs, source: header|usage_endpoint|user, observed_at_epoch_secs, standing, paid}`.

## 7. Verification

- Unit: header parsing, standing/pace math, ranking per policy, cost estimates, Firecrawl JSON
  parsing (v2 + legacy shape).
- Loopback integration (`tests/search_tests.rs`): Firecrawl request mapping; Brave header
  observation updates the snapshot; an exhausted Tavily snapshot is skipped in `balanced`;
  `free-only` refuses an unknown provider and falls to DuckDuckGo; usage endpoint refresh
  against a mock server.
- Gates: `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`,
  `cargo test --features cronet`, goldens and reference blocks regenerated.
