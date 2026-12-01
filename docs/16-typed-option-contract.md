# Milestone 16 — Typed Option Contract

## 1. Purpose and Scope

Every `pleb` operation option is declared separately on each surface. Measured at `v0.7.1`:

1. **Four declarations per option.** A fetch option exists as:
   - a clap field in `src/main.rs`;
   - a hand-written JSON Schema property in `src/schema.rs` (about 230 lines of `json!` property builders cover the six tool inputs);
   - a parser call in `src/mcp.rs`, using nine `opt_*`, `required_str` and `parse_opt_enum` helpers plus per-tool parse blocks;
   - a `FetchOptions` literal in each of `main.rs` and `mcp.rs`.

   Its default is restated three times: the clap `default_value`, the MCP `unwrap_or`, and a schema description such as `"Default 8"`. Its documentation is maintained by hand in `README-FULL.md`, `llms-full.txt` and `skills/pleb/SKILL.md`. Milestone 14's `--resource-kind` touched `main.rs` 6 times, `mcp.rs` 8 times and `schema.rs` 3 times before any behavior.
2. **Three copies of cross-field rules.**
   - The CLI fetch branch raises `invalid_input` from 37 sites.
   - `call_fetch` raises `-32602` from 23 sites, re-checking the shared subset in different wording (`--no-navigate is passive …` versus `'no_navigate' is passive …`).
   - `canonical_input` restates them as Draft 2020-12 conditionals.

   Only projection rules (`validate_projection_options`) and digest syntax (`validate_fetch_options`) are shared today.
3. **Divergent bounds.** The CLI silently clamps:
   - `search --limit` to `1..=20`;
   - `crawl --depth` to `5`, `--max-pages` to `50` and `--max-attempts` to `200`;
   - `map --limit` to `5000` and `--max-attempts` to `200`;
   - `fetch --concurrency` to `1..=16`.

   MCP rejects the same values with `-32602`.
4. **Two names per concept.** Robots policy is spelled `--respect-robots`, `--no-robots` and `respect_robots`. Sitemap use is `--no-sitemap` on the CLI and `use_sitemap` on MCP. The batch delivery budget is `max_chars_per_url` (characters) beside `max_bytes` (bytes). `no_rewrite` overlaps `source=none`, and `expand` overlaps `reveal`. The option `extract` collides with the `extract` command and the `pleb_extract` tool. `section` and `sections` both exist on MCP. There are nine hidden `--render` aliases plus `md`, `txt`, `ax` and `ddg`, and enum values are case-insensitive.
5. **Network flags on offline commands.** `--proxy`, `--timeout`, `--cdp-url` and seven other network flags are `global = true`. `pleb extract --help` therefore lists them, and `extract` carries a special-case rejection of `--max-response-bytes`.
6. **No catalog headroom.** The hand-written 6-tool `tools/list` array serializes to `8,186` bytes, against Milestone 14's `< 8,192` gate.

Milestone 16 makes each option one typed declaration. The CLI parser, the MCP parser, the `tools/list` and `pleb schema` input schemas, and the reference documentation are all derived from it. Each operation also gets one validator, and both surfaces adopt one vocabulary. The change breaks CLI flags and MCP parameter names, and ships as the next minor version.

### Relationship to Milestones 14 and 15

- **Milestone 14** — kept:
  - the `pleb schema` catalog layout and `contract_version: 1` (the catalog document's shape is unchanged; parameter content is versioned by `pleb_version`);
  - negotiated `structuredContent` and wire budgeting;
  - the `PublicFetchRequest` authority boundary;
  - hand-written output and error schemas.

  **Replaced:** the hand-written input property builders.
- **Milestone 15** — Milestone 16 lands before Milestone 15 persists any `SnapshotRecord` or registers `pleb_evidence`. Consequences for Milestone 15:
  - It declares `pleb_evidence` input as a typed argument composite with an `action` tag, using the machinery defined here.
  - It persists `ExtractOptions` under the final field names (`scope`, `reveal`).
  - Its item that moves traversal limits and batch-option lists is absorbed: Milestone 16 moves the limits into `src/arguments/` and deletes the batch-option lists in favor of group property sets.

  Wave 4 updates `docs/15-local-evidence-snapshots-and-citations.md` to the final names.

### Explicit Non-Goals

- **No generated output schemas.** CLI and MCP output schemas stay hand-written in `src/schema.rs`. Milestone 14's real-payload validation tests already pin them to the serialized types. MCP structured results are assembled as JSON values under wire budgeting, so deriving their schemas needs typed structured-result structs, which is a separate change.
- **No authority changes.** `PublicFetchRequest` remains the public batch authority, and guest payloads never deserialize into `FetchOptions`. Arguments are a distinct type, validated into domain options.
- **No declarative rule engine.** Cross-field rules stay as Rust code. Canonical schema conditionals stay hand-written, pinned by an agreement test.
- **No new tools.** No changes to MCP protocol negotiation, `structuredContent` shapes or wire budgets.
- **No input tolerance beyond Section 2.** No enum aliases, no case folding, and no comma-separated MCP lists.

---

## 2. Decisions

| Decision | Choice | Rationale |
|---|---|---|
| Declaration source | Leaf argument groups derive `clap::Args`, `serde::Serialize`, `serde::Deserialize` and `schemars::JsonSchema` | One field becomes the flag, the parameter, the schema property, the help text and the description. |
| Cross-field rules | One `validate()` per operation, shared by both surfaces | The CLI and MCP copies differed in wording and coverage. |
| Canonical schema conditionals | Hand-written in `schema.rs`, pinned by an exhaustive agreement test against `validate()` | A rule interpreter would replace readable checks with machinery; the agreement test catches drift. |
| Out-of-range work parameters (`limit`, `depth`, `max_pages`, `max_attempts`, `scroll`, `concurrency`) | Rejected on both surfaces | One meaning per value; fail loud. |
| Delivery budgets (`max_bytes`, `max_output_bytes`) | Capped by the surface ceiling, with `truncated` and `next_offset` reported | Delivery is self-describing and continuation works. |
| Integral JSON numbers (`5.0`) for integer parameters | Accepted | Some MCP clients serialize every number as a float; Milestone 14 pins this behavior. |
| JSON `null` and empty arrays | Equivalent to absent, including inside `requests` items | One rule for every parameter. |
| Enum values | Lowercase and case-sensitive, with no aliases | One spelling; parse errors list the valid values. |
| MCP parsing | Each leaf group deserializes independently through `serde_path_to_error`; `#[serde(flatten)]` is not used | See the prototype note below. |
| Surface-specific enum subsets | Distinct types (`DocumentFormat`, `ResourceListing`) | A schema override plus a validator rule would declare the subset twice. |
| Network flags | Flattened only into commands that build a network runtime | Offline commands reject them as unknown flags. |
| Ordering with Milestone 15 | Milestone 16 first | Milestone 15 then builds `pleb_evidence` on typed arguments and persists only final names. |

**Prototype note.** A prototype with `schemars 1.2.3` and `clap 4.6` confirmed that one struct derives all four traits. It also showed that serde `flatten` drops the parameter from errors (`invalid type: string "x", expected usize`), while per-group deserialization yields `max_bytes: invalid type: string "x", expected usize`.

---

## 3. Unified Vocabulary

| Concept | Before | After (CLI / MCP) | Default |
|---|---|---|---|
| Robots policy | `fetch --respect-robots`; `crawl`/`map --no-robots`; MCP `respect_robots` on all three | `--robots respect\|ignore` / `robots` | `fetch`: `ignore`; `crawl`, `map`: `respect` |
| Sitemap discovery | CLI `--no-sitemap`; MCP `use_sitemap` | `--no-sitemap` / `no_sitemap` | `false` |
| Batch delivery budget | MCP `max_chars_per_url` (chars, default 12,000, total 120,000) | `max_bytes` (UTF-8 bytes per item) | `12,000` per item; at most `120,000 / item_count` |
| Hidden panels | `--expand none\|tabs\|all` and `--reveal none\|tabs\|disclosures\|all` | `--reveal none\|tabs\|disclosures\|all` / `reveal` (Section 4.6) | `none` |
| Representation selection | `--source auto\|negotiate\|none` and `--no-rewrite` | `--source auto\|negotiate\|literal` / `source` (`literal` disables host rewrites, forge raw-source and negotiation) | `auto` |
| Extraction scope | `--extract clean\|article\|full` / `extract` | `--scope clean\|article\|full` / `scope` | `clean` |
| Raw bytes | `--format raw` | CLI-only `--raw` output mode, beside `--stage`; `OutputFormat::Raw` and its unreachable extraction arms are deleted | — |
| Section selectors | CLI repeatable `--section`; MCP `section` or `sections` | `--section` (repeatable) / `sections` | none |
| Enum spellings | Aliases `browser`, `render`, `js`, `kitesurf`, `remote`, `network`, `fast`, `no-js`, `nojs`, `md`, `txt`, `ax`, `ddg`; case folding | Canonical lowercase values only | — |
| MCP list inputs | `stage_resources` accepted as a comma-separated string | Arrays only; the CLI keeps `--stage-resources a,b` | — |
| Text inputs | Blank `focus`, `site`, `path_filter`, `wait_for_selector` silently treated as absent | Rejected as blank | — |

**Boolean rule.** Every boolean option defaults to `false` and is named for what `true` does: `no_cache`, `no_images`, `no_links`, `no_sitemap`, `no_navigate`, `include_leaves`, `metadata_only`, `outline`, `urls_only`, `extra_snippets`.

**Bounds.** Each bound is declared once, as a `Bounded` type alias (Section 4.3):

| Parameter | Operations | Range | Default |
|---|---|---|---|
| `limit` | `search` | `1..=20` | `8` |
| `depth` | `crawl` | `0..=5` | `2` |
| `max_pages` | `crawl` | `1..=50` | `10` |
| `max_attempts` | `crawl` | `1..=200` | `max(2 × max_pages, max_pages + 4)` |
| `max_attempts` | `map` | `1..=200` | `20` |
| `limit` | `map` | `1..=5000` | `100` |
| `scroll` | `fetch` | `0..=20` | `0` |
| `concurrency` | CLI `fetch` | `1..=16` | `4` |
| `sections` | `fetch`, `extract`, `requests` items | at most `16` selectors | none |
| `urls`, `requests` | MCP `pleb_fetch` | at most `10` items | — |
| `max_bytes`, `max_output_bytes` | delivery budgets | `>= 1`; single-document MCP delivery ceiling `262,144` | per operation |

---

## 4. Typed Arguments (`src/arguments/`, `src/cli.rs`)

### 4.1 Module Layout

| File | Contents |
|---|---|
| `src/arguments/mod.rs` | Value types; `ArgumentError`; `parse_group`; `ValidationContext`; the `tools/list` compaction transform; `reference_table` |
| `src/arguments/document.rs` | `TextArguments`, `SelectionArguments` |
| `src/arguments/fetch.rs` | Fetch leaf groups, `FetchArguments`, `BatchItemArguments` and fetch validation |
| `src/arguments/extract.rs` | `ExtractArguments` and offline validation |
| `src/arguments/search.rs` | `SearchArguments` |
| `src/arguments/traversal.rs` | `CrawlArguments`, `MapArguments` |
| `src/cli.rs` (library) | The clap `Cli`, `Command` and the CLI wrappers, so tests and the reference generator can introspect `Cli::command()`. `src/main.rs` keeps only dispatch. |

### 4.2 Leaf Groups and Composites

Leaf groups derive all four traits and deserialize independently. Composites derive `clap::Args` and `JsonSchema`, and flatten their leaves with `#[command(flatten)]` and `#[schemars(flatten)]`. A composite parses an MCP argument map leaf by leaf:

```rust
/// Per-item document selection; every field may be overridden by an MCP `requests` item.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default)]
#[serde(default)]
pub struct SelectionArguments {
    /// Query-focused BM25 projection over Markdown or text.
    ///
    /// Uses `max_bytes` when given, otherwise a 16,000-byte budget.
    #[arg(long)]
    pub focus: Option<NonblankString>,
    /// Markdown sections by heading, including subsections.
    #[arg(long = "section", value_name = "SELECTOR")]
    #[schemars(length(max = MAX_SECTION_SELECTORS))]
    pub sections: Vec<NonblankString>,
    /// Heading outline with subtree sizes instead of the body.
    #[arg(long)]
    pub outline: bool,
    /// UTF-8 byte budget for the delivered content.
    #[arg(long)]
    pub max_bytes: Option<ByteCount>,
    /// Resource descriptor kinds to keep.
    #[arg(long = "resource-kind", value_name = "KIND")]
    pub resource_kinds: Vec<ResourceKind>,
    /// Omit the body and return metadata only.
    #[arg(long)]
    pub metadata_only: bool,
}

/// Options shared by CLI `pleb fetch` and MCP `pleb_fetch`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default)]
pub struct FetchArguments {
    #[command(flatten)] #[schemars(flatten)] pub document: FetchDocumentArguments,     // format, resources, offset, no_navigate
    #[command(flatten)] #[schemars(flatten)] pub text: TextArguments,                  // scope, reveal, tools, no_images, no_links
    #[command(flatten)] #[schemars(flatten)] pub selection: SelectionArguments,
    #[command(flatten)] #[schemars(flatten)] pub acquisition: AcquisitionArguments,    // render, source, robots, no_cache, expected_sha256, stage_resources
    #[command(flatten)] #[schemars(flatten)] pub browser: BrowserActionArguments,      // scroll, wait_for_selector
}

impl FetchArguments {
    pub fn from_map(arguments: &Map<String, Value>) -> Result<Self, ArgumentError> {
        Ok(Self {
            document: parse_group(arguments)?,
            text: parse_group(arguments)?,
            selection: parse_group(arguments)?,
            acquisition: parse_group(arguments)?,
            browser: parse_group(arguments)?,
        })
    }
}
```

The groups are shared as follows:

- **`extract`** shares `TextArguments` and `SelectionArguments`. It declares its own `format: DocumentFormat` (`markdown|html|text`) and `resources: ResourceListing` (`none|manifest`), plus `offset`, `url`, `content_type` and `content` or `artifact_path`. `fetch` uses `format: OutputFormat` (`markdown|html|text|axtree`) and `resources: ResourcePolicy`.
- **CLI wrappers** in `src/cli.rs` flatten a composite and add the CLI-only fields:
  - `fetch`: positional `urls`, `--raw`, `--stage`, `--referer`, `-o/--output`, `--concurrency`, `--jsonl`, `--storage-state`, `--cookie-domain`, `--output-dir`;
  - `extract`: positional `INPUT` and `--max-input-bytes`.
- **MCP wrappers** in `src/mcp.rs` add the target parameters (`url`, `urls`, `requests`). A `requests` item is `BatchItemArguments`: `url`, `SelectionArguments` and `expected_sha256`, with `#[schemars(deny_unknown_fields)]`.
- **Derived lists.** The lists `BATCH_ITEM_OPTIONS`, `REQUESTS_EXCLUDED_OPTIONS` and `BATCH_FORBIDDEN_OPTIONS` are deleted:
  - item overrides are the property names of `SelectionArguments` plus `expected_sha256`;
  - public-batch exclusions are `BrowserActionArguments` plus `stage_resources`.

  Both are read from the generated schema.
- **Option enums** derive `clap::ValueEnum`, `Serialize`, `Deserialize` (`rename_all = "snake_case"`) and `JsonSchema`, with no `ignore_case`. These are: `OutputFormat`, `DocumentFormat`, `ExtractionScope` (renamed from `ExtractMode`), `RevealPolicy`, `RenderMode`, `SourceMode`, `RobotsPolicy`, `ResourcePolicy`, `ResourceListing`, `ToolPolicy`, `ResourceKind`, `SearchProvider`, `SearchMode` and `Freshness`. Domain options adopt the same names: `ExtractOptions { scope, reveal, … }`. `FetchOptions.apply_rewrites` is deleted and derived from `source != SourceMode::Literal`.

### 4.3 Value Types

- **`Bounded<const MIN: u64, const MAX: u64, const DEFAULT: u64 = MIN>`** implements:
  - `FromStr` for clap;
  - `Deserialize`, which accepts integral JSON numbers including `5.0`;
  - `Serialize`, `Display` and `Default` (`DEFAULT`);
  - `JsonSchema` (`type: integer`, `minimum`, `maximum`).

  Out-of-range input fails on both surfaces with `must be between MIN and MAX`. The aliases are:
  - `SearchLimit = Bounded<1, 20, 8>`
  - `CrawlDepth = Bounded<0, 5, 2>`
  - `CrawlPageCount = Bounded<1, 50, 10>`
  - `TraversalAttempts = Bounded<1, 200>` (crawl: `Option`)
  - `MapAttempts = Bounded<1, 200, 20>`
  - `MapUrlCount = Bounded<1, 5000, 100>`
  - `ScrollSteps = Bounded<0, 20, 0>`
  - `BatchConcurrency = Bounded<1, 16, 4>`
  - `ByteCount = Bounded<1, { u64::MAX }>`

  `SEARCH_LIMIT`, `CRAWL_DEPTH_LIMIT`, `CRAWL_PAGE_LIMIT`, `TRAVERSAL_ATTEMPT_LIMIT` and `MAP_URL_LIMIT` are deleted from `src/schema.rs`.
- **`NonblankString`** trims and rejects blank input. Its schema is `type: string`, `minLength: 1`, `pattern: \S`.
- **`HttpUrl`** checks syntax through `fetch::parse_http_url` and carries the existing schema pattern. Authority checks (userinfo, private hosts, public egress) stay in `PublicUrl::parse` during validation.
- **`Sha256Digest`** accepts exactly 64 hex digits, normalized to lowercase. It replaces both `normalize_sha256_hex` call sites and the digest syntax check in `validate_fetch_options`.

### 4.4 MCP Parsing

1. Remove `null`-valued keys from the argument map.
2. Reject any key outside the tool's generated property set, keeping Milestone 14's message: `unknown argument '<key>' for <tool>`. `requests` items are checked against `BatchItemArguments`'s property set, with errors indexed as `requests[<i>]`.
3. Deserialize each leaf group through `serde_path_to_error`. A failure becomes `-32602` with the full path, for example `invalid 'requests[3].max_bytes': invalid type: string "x", expected an integer between 1 and 18446744073709551615`.
4. Call the operation's `validate()`.

The `opt_*`, `required_str`, `parse_opt_enum`, `opt_string_list` and `json_as_u64` helpers are deleted.

### 4.5 One Validator per Operation

- **Signature.** `FetchArguments::validate(self, context: &ValidationContext) -> Result<FetchPlan, ArgumentError>` owns every rule shared by both surfaces. The result `FetchPlan` carries `FetchOptions`, `metadata_only`, and whether the request attaches passively.
- **Rules it owns:**
  - projection and slicing rules, moved from `validate_projection_options`;
  - digest rules;
  - browser-action rules;
  - `axtree` requires CDP;
  - passive-attach (`no_navigate`) rules;
  - reveal mechanism selection.
- **Runtime context.** `ValidationContext` is built from `RuntimeConfig` before any `RuntimeContext` exists. It holds whether a CDP endpoint is configured and of which kind (page or browser), and whether a proxy is configured.
- **Other operations.** `ExtractArguments`, `SearchArguments`, `CrawlArguments` and `MapArguments` follow the same pattern.
- **Surface-only rules.** Each wrapper validates its own fields after `validate()`:
  - CLI: `--raw`, `--stage`, `--output`, `--jsonl`, `--storage-state`, `--output-dir`, batch shape, and terminal checks;
  - MCP: `url`/`urls`/`requests` exclusivity.

  Public batch items still pass through `PublicFetchRequest`, which now receives validated `FetchOptions`. The re-validation calls inside `fetch_document` paths become `debug_assert!`s.
- **`ArgumentError`** carries a message template, the snake_case parameter names it mentions, and optional detail. It renders names through `Surface::param` as `--max-bytes`, `--render cronet`, `'max_bytes'` or `render='cronet'`. The CLI maps it to `invalid_input` (exit `1`) and MCP to `-32602`. Messages for one rule differ across surfaces only in parameter spelling.

### 4.6 Reveal Mechanism

`ExpandPolicy` and `ExtractOptions.expand` are deleted. `reveal` is one policy whose mechanism follows the render path:

- **Browser renders.** With `render` set to `auto`, `cef` or `cdp` and `reveal != none`, pleb keeps today's browser escalation and clicks controls before capture. Static in-DOM rescue then runs on the captured DOM with the same policy.
- **Static rescue only.** These paths rescue panels already present in the DOM and never click:
  - `render=cronet` (today an error);
  - MCP public batch, where `PublicFetchRequest` forces Cronet and now permits `reveal`;
  - passive attach (`no_navigate`), because passive attach never mutates the page;
  - offline `extract`.

  `--render cronet --reveal tabs` replaces `--expand tabs`.
- **New static variant.** Static rescue gains `disclosures`: paired `[aria-expanded="false"][aria-controls]` disclosures without tabpanels. `all` keeps today's tabs-plus-disclosures rescue.
- **`axtree`.** With `format: axtree`, `reveal` applies clicks under CDP; static rescue does not apply.
- **UI-gate cues.**

  | Gate | Context | Suggested parameters |
  |---|---|---|
  | In-DOM | Document acquired over Cronet | `--render cronet --reveal tabs` / `render='cronet' reveal='tabs'` |
  | In-DOM | Offline `extract` | `--reveal tabs` |
  | Unmounted | — | `--reveal` (browser) |

### 4.7 Network Option Scoping

`NetworkArguments` is flattened only into commands that build a network `RuntimeConfig`: `fetch`, `search`, `crawl`, `map`, `mcp`, `daemon` and `status`, plus any `auth` subcommand that probes CDP Access. It holds:

- `--proxy`, `--timeout`, `--max-response-bytes`, `--cef-timeout`;
- `--no-web-bot-auth`;
- `--cdp-url`, `--cdp-timeout`, `--prefer-cdp`;
- `--no-daemon`, `--daemon-idle-timeout`.

`--state-dir`, `--verbose`, `--quiet` and `--json` stay global. On `schema`, `extract`, `skill` and `hook`, network flags are unknown flags, so `extract`'s special-case `--max-response-bytes` rejection is deleted. Environment variables keep working wherever their flag applies.

---

## 5. Generated Schemas

- **`tools/list`.** Each tool's `inputSchema` is generated from its MCP wrapper with `SchemaSettings::draft2020_12()`, `inline_subschemas = true` and no `$schema` member. A compaction transform in `src/arguments/mod.rs` then:
  - removes non-standard `format` members (`uint`, `uint64`);
  - removes `default` members equal to `null`, `false` or `[]`;
  - collapses `type: [T, "null"]` to `type: T`;
  - keeps only the first paragraph of each description.

  Cross-field conditionals stay out of `tools/list`, as in Milestone 14.
- **`pleb schema` `mcp_input`.** Generated property schemas without compaction: full descriptions, nullable types and defaults. They are combined with the hand-written cross-field conditionals in `canonical_input`, which is rewritten against the new names. `src/schema.rs` keeps the conditionals, the output and error schemas, and catalog assembly. It no longer builds an input `properties` object by hand.
- **Description source.** A field's doc comment is its single description. The first paragraph feeds `-h` and `tools/list`; the full comment feeds `--help` and `pleb schema`. Defaults appear as `default` members, never restated in prose.
- **Size gate.** The compact 6-tool `tools` array is at most `8,186` bytes (no growth over `v0.7.1`) and below `8,192`. Once Milestone 15 registers `pleb_evidence`, its 7-tool ceiling of `< 9,216` bytes applies.

---

## 6. Generated Reference Documentation

- **Generator.** `pleb::arguments::reference_table(operation)` renders one Markdown table per operation, with the columns `CLI flag | MCP parameter | Type | Default | Description`.
  - It joins `Cli::command()` arguments to schema properties by field identifier.
  - CLI-only rows show `—` for MCP, and MCP-only rows (`url`, `urls`, `requests`) show `—` for the CLI.
  - Bounds and enum values come from the generated schema.
- **Placement.** The tables sit between `<!-- pleb:reference <operation> -->` and `<!-- /pleb:reference -->` markers in `README-FULL.md` and `llms-full.txt`. They replace the hand-written option tables there. Prose, worked examples and recipes stay hand-written.
- **Freshness.** `tests/cli_tests.rs::reference_blocks_are_current` fails when a committed block differs from the generator's output. To rewrite the blocks, run:

  ```bash
  PLEB_UPDATE_REFERENCE=1 cargo test --features cronet --test cli_tests reference_blocks_are_current
  ```
- **Stale-mention check.** `skills/pleb/SKILL.md`, `README.md`, `llms.txt` and the prose of `README-FULL.md` and `llms-full.txt` stay hand-written. `documented_invocations_use_existing_options` checks them:
  - every `pleb <command> … --flag` in a code span or block names a flag that `Cli::command()` defines on that subcommand or globally;
  - every JSON `arguments` object in a `pleb_*` example passes the MCP parser.
- **Retired checks.** The substring lists in `adversarial_status_json_defaults_and_readme_contract_parity` that assert option names are removed. Capability and branding anchors remain.

---

## 7. Dependency-Ordered Waves

The Tier-3 roles from `AGENTS.md` apply: `coordinator` (header commit, linear landing, push, `cargo install`), `contract-author` (owns `src/` and the docs), `contract-verifier` (owns `tests/`; writes agreement tests and failing-first regressions before the author's change lands; never edits `src/`), and `pipeline-reducer` (barrier Subtraction Pass). Waves run sequentially: every slice meets in `src/mcp.rs` and the `src/main.rs` dispatch, so parallel slices would only trade wall time for rebase conflicts.

### Wave 1 — Header Commit (`coordinator`)

One commit on `main` that passes `cargo check --all-targets --features cronet` and the existing suite with tests adapted to the new names. It:

- adds `schemars = "1.2"` and `serde_path_to_error = "0.1"`;
- extracts `src/cli.rs`;
- adds `src/arguments/` with the value types, `ArgumentError`, `parse_group` and the compaction transform; the `Bounded` aliases are the single declaration of each range, and the domain limit constants are derived from them;
- makes the enum renames and derives, and deletes the aliases and `ignore_case`;
- adds `SourceMode::Literal` and deletes `--no-rewrite` and `apply_rewrites`;
- deletes `OutputFormat::Raw`; CLI `--raw` routes to `fetch_raw` and rejects `--format`, `--scope` and the projection flags;
- adds `RobotsPolicy` and moves both surfaces to `robots`, `no_sitemap`, `scope` and `sections`;
- moves `README-FULL.md`, `llms-full.txt` and `skills/pleb/SKILL.md` to the renamed flags;
- adapts call sites mechanically across `src/` and `tests/`.

Leaf groups, composites, `ValidationContext` and the `validate()` bodies land with their first consumers in Waves 2 and 3, so no declaration exists without a caller.

### Wave 2 — Fetch and Extract on Typed Arguments

- **Parsing.** CLI `fetch`/`extract` and MCP `pleb_fetch`/`pleb_extract` parse into composites. `FetchArguments::validate` and `ExtractArguments::validate` own all shared rules, and the imperative duplicates in `main.rs` and `mcp.rs` are deleted.
- **Batch.** `BatchItemArguments` replaces `parse_batch_request` and `apply_fetch_projection`. The batch-option lists are derived from groups. With `requests`, top-level `offset` stays excluded too, because a shared offset could break an item's own selection rules. `max_chars_per_url` is deleted and per-item `max_bytes` budgets apply. MCP `stage_resources` accepts arrays only.
- **Reveal.** Replaces `ExtractOptions.expand` with `reveal: RevealPolicy`, deletes `--expand` and `ExpandPolicy`, and implements the reveal mechanism (Section 4.6): static `disclosures` rescue, public-batch static `reveal`, passive-attach static `reveal`, and cronet static `reveal`. Updates the UI-gate cue wording.
- **Schemas.** `tools/list` and `pleb schema` inputs for `pleb_fetch` and `pleb_extract` become generated. `canonical_input` conditionals are rewritten for fetch and extract. To fit the `8,186`-byte gate, compaction also drops descriptions below top-level parameters (array items and `requests` item properties) and spells documented enum variants as a plain `enum`.

### Wave 3 — Search, Crawl, Map, and Network Scoping

- **Parsing.** `search`, `crawl` and `map` parse on both surfaces into `SearchArguments`, `CrawlArguments` and `MapArguments`. `Bounded` rejection replaces every CLI clamp and literal default. These operations share no cross-field rule, so each converts infallibly through `plan()` instead of `validate()`.
- **Scoping.** `NetworkArguments` is scoped (Section 4.7). No `auth` subcommand probes CDP Access, so none takes the network flags, and `auth status` no longer reads `--no-web-bot-auth`. Among `daemon` actions only `daemon run` builds a runtime, so only it takes them. Network flags follow the subcommand name, because clap accepts flags before a subcommand only when they are `global`.
- **Deletions.** The last MCP helpers, the input property builders in `schema.rs`, and the derived limit constants go. `tools/list` becomes fully generated and passes the size gate; `pleb_status` keeps its hand-written empty input. To fit the gate, compaction also drops the `null` member of optional enums and `minLength: 1` beside a pattern that requires a non-whitespace character.
- **Gates.** The default-agreement and enum-spelling gates (Section 8, gates 1–2) live in `tests/cli_tests/schema.rs` beside the other catalog tests.

### Wave 4 — Reference Documentation and Barrier

- **Documentation.**
  - The reference generator, markers and the two documentation tests.
  - `README-FULL.md`, `llms-full.txt`, `README.md`, `llms.txt` and `skills/pleb/SKILL.md` move to the generated reference blocks.
  - `docs/15-local-evidence-snapshots-and-citations.md` moves to the final names (`scope`, `reveal`), and its limit- and list-relocation item is marked as covered by Milestone 16.
- **Barrier.** `pipeline-reducer` runs the whole-repo Subtraction Pass behind the barrier. `coordinator` pushes `main` and runs `cargo install --path . --features cronet --locked`.

---

## 8. Verification and Gates

**Standing gates on every commit:**

- `cargo fmt --check`;
- Cronet and default `cargo clippy --all-targets -- -D warnings`;
- Cronet and default `cargo test`;
- `corpus_evaluation` `ratchet == 1.000` with original-cohort density `>= 0.522`;
- `untyped_error_matches == 0`.

**Feature gates**, starting in the wave that introduces each feature. Tests live in `tests/arguments_tests.rs` unless noted.

1. **Default agreement.** For every operation, parsing the CLI with no optional flags and parsing MCP `{}` (plus required targets) serialize to identical argument values.
2. **Enum spelling.** For every variant of every option enum, the clap possible-value name, the serde name and the schema `enum` member are equal.
3. **Rule agreement.** Over each rule family's finite domain, canonical schema acceptance equals `validate()` acceptance. The context has CDP configured, no proxy, and an anonymous runtime. The families:
   - **Projection:** `format` × `focus` × `sections` count `0/1/2` × `outline` × `offset`.
   - **Acquisition:** target mode × `format` × `render` × `reveal` × `scroll` × `resources` × `stage_resources` × `source` × `robots`.
4. **Message parity.** For each rule, the CLI and MCP messages differ only in parameter spelling.
5. **Bounds rejection.** These are failing-first regressions: they fail before Wave 3, and afterwards each exits `1` with `invalid_input`, while the matching MCP calls return `-32602`:
   - `search --limit 50`
   - `crawl --depth 9`
   - `crawl --max-pages 80`
   - `map --limit 6000`
   - `fetch --concurrency 32`
   - `fetch --scroll 21`
6. **Reveal mechanism.**
   - `--render cronet --reveal tabs` and an MCP `urls` batch with `reveal: "tabs"` rescue in-DOM tabpanels without a renderer.
   - Static `disclosures` rescue has an extract test, paired with an inverse test: a disclosure outside the main landmark stays pruned.
   - `reveal` with `no_navigate` performs no clicks.
7. **MCP parsing.**
   - Path-qualified errors for top-level and `requests[i]` parameters.
   - `null` and empty arrays behave as absent.
   - Integral floats are accepted.
   - Unknown keys keep Milestone 14's message.
8. **Network scoping.** `pleb extract --proxy socks5://127.0.0.1:1` exits `1` as a usage error. `PLEB_PROXY` still applies to `fetch`.
9. **Catalog.** The generated compact `tools` array is at most `8,186` bytes, and `tools_list_matches_catalog_properties_without_privileged_or_future_inputs` passes against the generated properties.
10. **Documentation.** `reference_blocks_are_current` and `documented_invocations_use_existing_options` pass.
11. **Single declaration.** Two conditions mark completion:
    - **Structural.** After Wave 3, `src/mcp.rs` contains no MCP input-parsing helpers, and `src/schema.rs` builds no input `properties` object by hand.
    - **Practical.** Adding a document-selection option touches only its field in `SelectionArguments`, its mapping in `validate()`, and its consumer; the schemas and reference tables regenerate.
