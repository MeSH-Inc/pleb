# 93 — Runtime optimization from acquisition to answer

1 January 2027 · Opening audit of [`b8f85ea`](https://github.com/MeSH-Inc/pleb/tree/b8f85ea4d13e6ff1c79eeac934dc68fa735d0850) · Production behavior unchanged

**Minimize the work, memory and time required to deliver a correct, complete and trustworthy answer to the agent.** Follow the request from the outside in to discover unnecessary work. Decide which layer should own each operation, implement from the bottom up, then measure the entire request again.

**Start with JSON number preservation.** Changing one numeric spelling in an 8,192-row search input from decimal digits to exponent notation increased peak RSS by about 6 MiB on the release CLI. The clean search path can build a second full JSON tree. The first acquisition experiment should count unnecessary HTML parses for documentation hints. The first cross-layer experiment should count PDF workers for a capped evidence capture. These three experiments can proceed independently. None requires a new global cache or a change to the public contract.

## Decision rules

1. Preserve the [compatibility contract](../STABILITY.md), [security boundaries](../SECURITY.md), source identity, citation bytes, completeness, cost limits, cancellation and recovery. A faster wrong answer fails. Check misses and failures as carefully as successes.
2. Compare equivalent delivered work. Track time to the first usable answer, completion and cleanup separately. Count origin and provider calls, redirects, browser escalations, bytes, passes, worker starts, CPU, peak and retained memory, lock time and I/O where relevant. A caller can finish while a worker still holds resources.
3. Prefer deleting work, then reducing its scope, improving the algorithm or representation, removing copies, reusing verified observations, scheduling independent work and finally tuning instructions. More concurrency can make elapsed time look better while increasing total work.
4. Weigh frequency, cost per occurrence and risk. Keep simplicity, dependency ownership and distribution size visible. A measured runtime improvement may justify a dependency, a larger binary or a slower build. Remove obvious development waste encountered along the way. [Build studies](90-build-times-and-compiler-choices.md) and [compiler trials](91-cinder-build-times.md) stay separate from this campaign.
5. Record the observed trade-off. Land clear wins, explain mixed results, and leave noisy or incomplete comparisons open. Retire a direction only with a structural limit or a controlled comparison showing a better alternative for the same workload and guarantees.

## W0 — Opening runtime measurements

The [probe](../bench/runtime_probe.py) drives the actual release executable and uses the [shared child runner and state isolation](../bench/eval_contract.py#L869). [Raw rows](93-runtime-baseline.csv) contain six rounds of 16 cases. Each case ran once before measurement. Each invocation starts a new process. Order reverses each round. The machine and filesystem remain warm. Cases share one disposable state directory, including ordinary usage accounting. The two HTTP cases use a single loopback origin, explicit Cronet mode, literal source, no daemon and no cache.

Apple M4 Pro, macOS 26.7.4 arm64, Python 3.14.11. Release CLI 1.2.1 with Cronet, build ID `366b3dc05a69aa3c`, matched against the checkout's build script and linked archive. Executable SHA-256 `bc3cac8cd6cb06efc01383a24395a23a68e68d92b2fccdf818970a8b596b893e`. Reproduce from the repository root with the pinned native archive available.

```sh
~/.local/bin/cargo build --release --locked --features cronet --bin pleb
python3 -B bench/runtime_probe.py target/release/pleb > /tmp/pleb-runtime-$$.csv
bash scripts/soak-daemon-mcp.sh --pleb-bin target/release/pleb --duration-secs 3
```

Medians below are milliseconds and MiB. Wall time includes child launch, temporary file setup, output readback and polling. CPU is the change in child user plus system time. Peak RSS comes from each child's `wait4` report. It cannot establish concurrent process-tree memory. The fixture server runs in the parent. The repeated run matched all 96 stdout digests, sizes and GET counts.

| Case | Wall ms | CPU ms | Peak MiB | Delivered stdout |
|---|---:|---:|---:|---:|
| Version | 7.27 | 4.65 | 8.13 | 11 B |
| Local PDF, one page, empty user password | 12.95 | 9.46 | 10.01 | 74 B |
| Markdown, cap / find / section with find | 9.34 / 9.46 / 9.67 | 6.41 / 6.61 / 6.83 | 10.45 / 10.61 / 10.83 | 1,987 / 69 / 1,954 B |
| HTML, same requests | 10.38 / 10.94 / 11.37 | 7.49 / 8.16 / 8.48 | 11.91 / 12.01 / 12.13 | Same as Markdown |
| JSON find, integers | 10.72 | 7.86 | 16.66 | 273 B |
| JSON find, one exponent | 12.92 | 9.56 | 22.75 | 284 B |
| JSON find, 8,191 exponents | 12.27 | 9.10 | 22.81 | 273 B |
| JSON fields, same three inputs | 9.56 / 10.09 / 9.41 | 6.78 / 7.01 / 6.59 | 15.73 / 15.73 / 15.73 | 73 B each |
| HTTP raw / find | 11.66 / 15.46 | 9.73 / 13.04 | 16.52 / 19.92 | 111,656 / 69 B |

**Why JSON goes first.** Replace zero, one or 8,191 occurrences of `10000` with the equal-length spelling `1.0e4`. Keep the final row and the query `ravenwood` fixed. Within each round, subtract integer from one-exponent find. The median differences were +6.09 MiB (range +5.94 to +6.09), +1.61 ms CPU and +2.06 ms wall (range +0.92 to +2.75). The one-exponent case must report an extra distinct spelling. `--fields 8191.relay` bypasses the rewrite and returns identical text across inputs. This isolates a promising branch for measurement. Its full observed difference includes other work such as aggregation. Only a same-input implementation comparison can establish savings.

**Where the evidence is weaker.** The guides contain 1,024 paragraphs with the only match in the appendix. All three find-only routes delivered identical text and both HTTP routes made one GET each. Adding a section to HTML find changed wall time by a paired median +0.19 ms with a range of −1.19 to +1.17 ms. That case delivers more text. Both comparisons include different output work. They cannot tell us the cost of an individual parse. Use pass counters first.

**Shared daemon control.** The separate [overlap test](../bench/soak_daemon_mcp.py#L176) completed 500 CLI fetches and 125 MCP sessions in 125 overlapping rounds. Daemon RSS rose from 16,752 to 17,088 KiB, all three descriptor samples were 13, requests matched exactly and shutdown left no children or socket. This three-second run checks overlap and cleanup. It cannot establish long-term growth, sustained throughput or tail latency.

This opening pass traced production paths across the repository. Only the workloads above were timed here. No live providers, external sites, native browser runs, Linux execution or release-profile comparisons are represented in these numbers. Source findings below describe operations and conditions at the pinned revision. Proposed savings remain unmeasured.

## Dependency decisions

The [manifest](../Cargo.toml) has 28 unconditional runtime dependencies, one Unix dependency and two macOS dependencies. The [lockfile](../Cargo.lock) lists 156 packages including pleb. Counting distinct name/version pairs in the normal and build graph including pleb gives 135 on Apple arm64 and 132 on each Linux target. Enabling Cronet leaves those counts unchanged. [Native linkage](../build.rs) adds work outside Cargo's registry graph.

```sh
for target in aarch64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
do
  ~/.local/bin/cargo tree --offline --locked --target "$target" -e normal,build --prefix none --format '{p}'
  ~/.local/bin/cargo tree --offline --locked --target "$target" -e normal,build --features cronet -d
done
```

| Family | Initial disposition and trigger for change |
|---|---|
| `serde_json`, `serde`, `schemars` | Investigate the extra tree in W3. Require lexical and schema parity. The [previous parser study](42-extract-parser-consolidation.md) found that number representation choices can change spelling. |
| `html5ever`, `pulldown-cmark`, `quick-xml`, `yaml-rust2`, `toml_edit` | First remove repeated calls and unnecessary conversions. Keep standards handling upstream. Measure configuration parsing separately from the document pipeline. |
| `hayro-syntax`, `hayro-cmap`, `hypher`, embedded CMaps | Count PDF starts, pages and layout passes first. Check font coverage, word boundaries, page offsets, structured rows and sandbox behavior on upgrades. |
| `url`, `idna`, suffix data, `unicase` | Preserve host identity and folded source spans. `url` also requires `idna`. Removing one direct declaration leaves that graph reachable. Measure cold suffix construction in W1. |
| `tokio`, `libc`, `ring`, `rustls`, `tokio-rustls`, `rustls-native-certs`, `core-foundation`, `security-framework` | Audit enabled features and initialization in the specific transport. Preserve trust evaluation, peer checks, CPU admission and cleanup. The macOS frameworks also serve native certificates. |
| `flate2`, `brotli-decompressor`, `ruzstd` | Compare decoded bytes, CPU, limits and high-water marks on identical encodings. Preserve bounded decoder admission and deadlines. |
| `anyhow`, `thiserror`, `base64`, `bitflags`, `clap`, `memchr` | Retain unless an unused feature or a measured cost warrants a change. Retain typed transport errors and generated surface parity. |
| Build, test and fuzz dependencies | Only `syn` appears at two versions in the graphs above. Both are pulled by production procedural macros. Changing the dev dependency alone cannot remove either. Review `proc-macro2`, test features and the [separate fuzz workspace](../fuzz/Cargo.toml) when their consumers change. |
| Cronet, CEF and data assets | Review [native pins](../data/native-deps.json), linkage, installers, notices and rollback together under the [native runbook](31-native-deps-bump-runbook.md). Check generated destination rules, reveal scripts, suffix and CMap inputs whenever touched. |

The graph check was offline. Normalize Cargo tree repetitions and count unique package name and version pairs, including the root. The update pass still needs a current upstream and advisory comparison. For every direct dependency and material transitive family record the consumer, uniquely activated features, current and candidate versions, supported targets, MSRV, runtime effect and disposition. Delete unused edges, absorb redundant helpers, trim features and consolidate where semantics match. Update retained dependencies in isolated families before measuring dependent changes. Document a blocker for each hold. Handle urgent fixes immediately and refresh affected controls.

Compare an in-house implementation only for a small, bounded contract with an independent oracle and a clear ownership advantage. Include the option of deleting an existing custom implementation. Check [cargo-deny policy](../deny.toml), Rust 1.92 compatibility, both transports, fuzz compilation, notices, SBOM and packaging as applicable. Separate native bumps and version changes from algorithm trials so each can be attributed and reverted.

## Bottom-up implementation waves

Use the [production import order](../tests/architecture_dag.rs#L16) to place changes. Wave numbers order dependencies. An independent experiment can start as soon as its own controls exist. A wave closes with a measured decision, which can be to leave the code alone. W1 and W2 have no proposed prerequisite rewrite for W3.

| Wave | First decision | Depends on |
|---|---|---|
| W1 | Which foundation costs recur on real requests? | W0 |
| W2 | Do copying and directory scans dominate cache or state operations? | W0 and relevant W1 observations |
| W3 | Can lexical number preservation avoid the second tree? | W0 JSON controls |
| W4 | Which HTML and section work can callers safely share or omit? | W0 guide controls |
| W5 | Can transport and browser owners deliver completed work earlier? | W1 resource and identity checks |
| W6 | Can a solo fetch skip producing a follower payload? | W2 generation rules and W5 ownership |
| W7 | Can one acquisition serve several views and one PDF worker serve a capped capture? | W3–W6 where relevant |
| W8 | Can map, evidence and search bound work by the results delivered? | W2, W4 and W7 |
| W9 | Can CLI and MCP emit equivalent results with fewer passes? | Stable W7–W8 outputs |
| W10 | Which remaining costs survive end-to-end measurement? | Accepted changes from earlier waves |

### W1 — Foundations, identity and admission

**Measure on demand.** [Public suffix initialization](../src/net_identity/public_suffix.rs#L164) inflates the embedded list, expands internationalized rules and builds a trie on first use. [OnceLock](../src/net_identity/public_suffix.rs#L274) amortizes it in a long-lived process. Compare a fresh authenticated CLI invocation using synthetic cookie state, a fresh invocation without cookie scoping and repeated same-process requests. Separate initialization from request time. Trial a generated table only if cold cost matters. Require identical results over all embedded rules, wildcard exceptions, private suffixes and Unicode and ASCII hosts. Include the generated asset in build identity.

Keep [CPU admission](../src/work.rs#L89), anchored private files, destination classification, auth scope and origin pacing explicit. Attribute queue wait, service time and post-cancel retirement separately. A test that cancels an admitted job must show the slot remains charged through actual exit. No general-purpose replacement for these primitives is justified by this pass.

### W2 — Policy, persistence and cache records

**Body copies and lock occupancy.** [Cache commits](../src/policy/page_cache.rs#L696) prepare a contiguous header and body, [copying the full body](../src/policy/page_cache.rs#L873) before dispatching blocking I/O. [Reservation](../src/policy/page_cache.rs#L1800) walks the directory and stats matching entries under exclusive lock. Sorting occurs only under pressure. The default profiles cap pages at 256 entries and indexes at 16.

* Measure bytes copied, metadata calls, lock wait and hold at empty, half and full occupancy. Separate inserts, replacements and 304 refreshes. Include concurrent writers and a clear between observation and commit.
* Try the existing [record parts writer](../src/policy/page_cache.rs#L746) with owned storage lasting through the blocking task. Keep the exact on-disk representation, checksums, generation and revision checks, stale cleanup, atomic publication and quota including the temporary file. Evaluate directory accounting separately. Avoid an additional mutable index unless scans dominate.

**State controls.** [History tickets](../src/history/storage.rs#L820) resolve config and metadata before acquisition. [Locked recording](../src/history/storage.rs#L845) checks state again after the request. A clear or policy change can occur between them. Count segment probes with history absent, enabled and rotated. Preserve the second authorization decision. [Usage appends](../src/usage/storage.rs#L120) check the journal tail under lock and retry compaction at growing thresholds. [Stats](../src/stats/report.rs#L417) gates the storage walk by section. Compare ordinary appends, compaction boundaries and concurrent stats reads before considering batching. Test interrupted lines, future records, retention, dropped events, rotation and reset with [history](../tests/history_tests.rs) and [usage](../tests/usage_persistence.rs) controls. The authoritative provider budget remains independently durable.

### W3 — Structured data and number identity

**First implementation experiment.** [Clean JSON projection](../src/extract/data.rs#L2405) parses a typed value. For find or eligible numeric focus, [number preservation](../src/extract/data.rs#L3225) scans the source. One qualifying token can trigger a rewritten buffer and another full parse. Distillation can retain the typed tree alongside the rewritten one. [NDJSON](../src/extract/data.rs#L3327) has a row-local variant.

1. Add test-only counters at the real parse and rewrite calls for typed parses, fallback parses, bytes rewritten and simultaneous retained representations. Replay the three numeric cases and the field controls. Add small objects, near-limit arrays, sparse and dense exceptional tokens and a last-row hit. Measure peak memory and CPU independently.
2. Compare retaining exceptional raw spellings alongside the typed representation, or carrying raw values only into the rows that need them. First target one retained tree and zero second full parses for the one-exponent input. Keep the integer and fields paths cheap. A second hand-written JSON grammar would expand the maintenance burden.
3. Verify literal search, actual spelling, type summaries, distinct counts, `-0`, large integers, trailing zeros, exponent signs, escaped strings, duplicate keys, malformed input, branch clipping and OpenAPI dispatch. Include a query for the exponent itself and a certified miss. Use [data tests](../src/extract/data_tests.rs#L1805) and [JSON integration tests](../tests/wave2_json_and_spa_apis.rs). Compare each candidate against the same input on the baseline binary. Reject an improvement obtained by conflating `1.0e4` and `10000`.

### W4 — HTML, classification and text selection

**Eliminate unused hint discovery first.** The ordinary [live draft](../src/fetch/mod.rs#L3893) decodes anonymous 200 HTML for [documentation hints](../src/docs_index/mod.rs#L399). The detector parses and walks a separate DOM over at most 128 KiB. [Persistence](../src/fetch/mod.rs#L3773) then declines `--no-cache`. A plain fetch that discards navigation has no remaining consumer. [Map](../src/crawl.rs#L1744) can still consume the hints even with caching disabled.

* Count full and prefix parses separately. Target zero hint parses for the proven no-consumer path. Then try reuse of a matching unmodified DOM for short documents. A full DOM can differ from a truncated prefix after malformed tags, late scripts or parser recovery.
* Exercise ordinary fetch and map with and without cache, hints present and absent, authenticated input, a multibyte boundary at 128 KiB, redirect and malformed markup. Require the same hint order, navigation, classification, challenge outcome and origin calls. Keep the ordinary [classification reuse](../src/classify.rs#L315).

**Section plus find.** [Finalization](../src/extract/mod.rs#L2699) first extracts uncapped sections, searches the whole document and can call [section extraction](../src/extract/focus.rs#L589) again when the lead exceeds the remaining cap. Both calls split and materialize the union. Try retaining selection ranges and emitting once after the match budget is known. Compare short and oversized sections, missing selectors, repeated headings, UTF-8, fences, PDF page context and authenticated redaction. Preserve match counts, offsets and completeness. The timing range above puts this behind hint discovery. The [find path](../src/extract/find.rs#L1230) already shares folded data. Profile 1 versus 16 phrases before replacing its matching algorithm.

### W5 — Transport, renderer and worker lifetime

**Separate latency from buffering.** The [CEF loop](../cef/renderer_core.h#L3195) requests a 25 ms sleep after pumping callbacks, including a tick in which the source may have completed. Timestamp completion, next wakeup and reply. Try suppressing only a terminal sleep. Keep parent, redirect, reveal navigation, cancellation and deadline checks. Run [settle controls](../tests/wave3_cef_settle.rs), then real native static, hydrated, navigating and stalled fixtures. The requested interval gives no estimate of the time this would save. [CDP](../src/transport/cdp/session.rs#L2182) already limits extra shadow serialization to custom-element pages. Count those RPCs separately.

**Large raw files.** [Cronet](../src/transport/cronet.rs#L1110) accumulates response bytes and the [daemon receiver](../src/daemon/protocol.rs#L786) buffers a frame. Measure 1, 8 and 16 MiB responses, direct and daemon, with file and stdout sinks. Compare a bounded private temporary file for file-only delivery. Check raw type, late truncation, wrong digest, classification, disk failure, cancellation, abandoned files and final atomic publication. Never expose an unverified prefix on stdout. Preserve [artifact limits](../src/artifacts.rs#L135). The [earlier file and connection controls](75-runtime-studies.md) do not establish end-to-end Rust savings. Public per-hop peer validation stays in force.

Retain bounded decompression, separate PDF supervision and dedicated CEF owners. The [native slot study](75-runtime-studies.md#native-cef-follow-up) measured lower memory with shared owners but worse warm performance and greater fault impact. Compare candidate changes with the same failure isolation.

### W6 — Runtime, daemon and session reuse

**A solo leader prepares a follower result.** [Acquisition](../src/fetch/acquire/mod.rs#L554) registers a leader, fetches the page, tries [digest storage](../src/fetch/acquire/cache.rs#L982) and builds a shared page before publication. For a fresh body of N bytes admitted to both stores, [session insertion](../src/runtime.rs#L437) copies N bytes under the mutex and [publication](../src/fetch/acquire/cache.rs#L902) clones N more even if nobody joined. Each [successful follower conversion](../src/fetch/acquire/cache.rs#L972) can copy N again. These counts describe cumulative copy volume. Peak RSS depends on which allocations coexist.

* First target zero publication copies for a solo reader. Close the join window and observe existing waiters together under the [table lock](../src/runtime.rs#L635). The table itself owns a receiver. A count sampled before closing races with a late join. Never hold the lock through async checks.
* Measure single, joined and cancelled readers over small and near-limit bodies. Test late join, leader cancellation, no-store, Set-Cookie, signed and authenticated requests, mismatched pins, clear and TTL. Verify [session reuse](../tests/wave3_session_reuse.rs), origin count, per-reader output, permit release and retained bytes after eviction.
* Separately measure [daemon digest store](../src/daemon/client.rs#L1033) bytes and time before publication. Eligible bodies up to 16 MiB may travel back to the daemon. Compare sharing immutable body bytes only if copy counts justify the extra lifetime. Preserve independent receipt verification and the distinct eligibility rules for pinned, concurrent, daemon and disk reuse.

### W7 — Fetch, projections and evidence capture

**One acquisition, several HTML parses.** [Search reads](../src/search/read.rs#L220) group related destinations and retain a singleton fast path. For ordinary grouped HTML, [projection](../src/fetch/mod.rs#L1497) gives [draft preparation](../src/fetch/representation.rs#L298) no prior decode or parsed tree. K members and F fallback-focus retries can invoke it K + F times. The [PDF branch](../src/fetch/mod.rs#L1382) already starts one worker for the group.

Measure groups of 1, 2 and 4 with hit, miss and mixed fragments. Count acquisitions, decodes, DOM builds, renders, PDF document clones and retained memory. First share immutable decoding and observations within the request. Share a prepared document only if base URL, recipe, scope, reveal, pruning and anchor handling agree. Compare per-member content, warnings, provenance, offsets, fallback and input order against individual projections of the same bytes. Keep singleton latency and cancellation as controls.

**One capture, two PDF workers.** [Save evidence](../src/evidence/ops.rs#L318) commits a canonical projection before display. A [byte cap alone](../src/extract/mod.rs#L313) disqualifies [canonical reuse](../src/fetch/mod.rs#L1842). The fallback [dispatches PDF extraction again](../src/fetch/representation.rs#L496). This affects successful otherwise-canonical PDF captures with a display limit. The local PDF probe above exercises a single extraction only.

Target two worker starts down to one for this narrow case. Derive the capped view from a proven equivalent intermediate. Keep archive bytes, page ranges, citations, partial status and receipt on display failure identical. Check uncapped, changed scope, text format, reveal, SVG guidance, digest failure, cancellation through [kill and reap](../src/extract/pdf/mod.rs#L357) and the [evidence integration tests](../tests/evidence_tests.rs#L3871). For static HTML find misses separately count the [hydration reparse](../src/fetch/mod.rs#L1887). Reuse a bound observation only when it preserves revocation of false absence.

### W8 — Map, evidence and search

| Path and structural finding | Smallest experiment and acceptance test |
|---|---|
| [Map](../src/crawl.rs#L1822) asks for [all page URLs](../src/docs_index/mod.rs#L134). Each backend clones the entire list before a nonfocused consumer can break. | Visit borrowed URLs and allocate only accepted results. Use limits 1, 5 and all with duplicate and out-of-path entries. Preserve format disclosure, ordering, seed interplay and final truncation. Retain the [existing ordered crawl and batch scheduler](75-runtime-studies.md#ordered-crawl-and-batch-scheduling-in-production). |
| [Structured citation reads](../src/evidence/ops.rs#L1041) load a [verified projection and index](../src/evidence/store.rs#L1613), then [hash and validate again](../src/extract/structure_view.rs#L183). Each successful [validation](../src/extract/structure.rs#L324) encodes the index for its size, and [digest](../src/extract/structure.rs#L215) encodes it again. | Count three index encodings on an intact structured document read. Try one bounded counting and hashing writer and keep the verification result tied to that exact projection and index. Reject substituted indexes, altered cells, sliced citations and oversized records. Retain validation at every untrusted boundary. |
| [Evidence ranking](../src/evidence/search.rs#L215) discards inline excerpts at matching unit 129. With snippets, N scanned snapshots and W distinct winning snapshots can require N + W verified reads [under the collection lock](../src/evidence/search.rs#L96). | Compare 127, 128, 129 and dense matches with clustered and dispersed winners. Retain bounded excerpts for early candidates and reread only missing winners if it reduces verified bytes and lock time within the memory cap. Keep the [reference BM25 and citation checks](../src/evidence/tests.rs#L1433), corruption and no-snippet controls. Update the [exact reread assertion](../src/evidence/tests.rs#L1592) to expect one read per distinct snapshot with an uncached winning excerpt after the initial scan, and none for fully covered winners. |
| [Auto site search](../src/search/mod.rs#L1788) takes a [fingerprint](../src/docs_index/mod.rs#L1183) via a full cache lookup before checking the search result. A result miss with a stable fresh index can [read it again](../src/docs_index/mod.rs#L799) before checking the parsed cache. Each [decode](../src/policy/page_cache.rs#L1488) verifies trailer and body. | Target two full verified reads down to one for this case. Carry the verified observation within the request, rechecking revision, generation, freshness and authority. Count reads on result hits, misses, stale entries and parsed hits. Race replacement and clear. Keep zero cold probes, proxy isolation, robots policy and verified public egress. |
| All four index backends sort then truncate. [MkDocs](../src/docs_index/mkdocs.rs#L246) even builds every matching excerpt first. [The caller](../src/docs_index/mod.rs#L1318) overfetches before path filtering. | Start with delaying snippets and String clones until selection in MkDocs. Then compare bounded ranking across formats using the existing score, URL and stable tie order. Preserve deduplication, exact symbol matches, path-prefix semantics, cancellation and [site-index tests](../tests/wave3_docs_index.rs). |

Profile provider routing with local endpoints, empty and warm caches, concurrent identical calls, rotated credentials, quota errors and delayed settlement. [Credentials](../src/search/mod.rs#L1179) already reuse unchanged inputs. [Budget refresh](../src/search/mod.rs#L4075) and pre-send checks can change the allowed provider and billable attempts. Count actual dispatches and confirmed costs. A saved request that changes ranking, crosses a budget or loses a pending hold fails.

### W9 — CLI, MCP and delivery

[Capped JSONL](../src/cli_output.rs#L585) measures an item that fits, then serializes it again. Compare one bounded output buffer that stops at overflow. Count encoding calls and peak bytes for exact fit, one byte over, escaped Unicode, oversized resources and closed pipes. Keep the uncapped writer, newline accounting, omission records, sections and offsets exact. [MCP](../src/mcp/mod.rs#L157) already uses borrowed length measurement. Exercise maximum request IDs, both profiles, cancellation and backpressure before considering a shared change. Preserve [synchronous CLI dispatch](../src/main.rs#L178) for cheap commands.

### W10 — End-to-end qualification and subtraction

Repeat the opening matrix and run longer warm daemon, persistent MCP, multi-origin, large PDF, index, archive and browser workloads on the accepted revision. Trace a cold fetch through outline, pinned follow-up, evidence read and final delivery. Compare requested and actual acquisitions, useful bytes, worker lifetimes and total CPU across the whole sequence. Remove caches, conversions, fallback code and dependencies made redundant by earlier work.

Only then compare the current [size-oriented release profile](../Cargo.toml) with targeted package overrides, speed-oriented optimization and LTO choices on identical workloads. Separate runtime PGO training inputs from measurement inputs. Report binary size, startup and steady-state costs together. Revisit a build inefficiency only when a real edit or release pattern demonstrates it.

## Landing and evidence

* Before coding, name the path, an expected change in work, a negative control, a failure case and the output oracle. Count actual calls at the production boundary. Keep measurement opt-in and local. Never persist private bodies or credentials in benchmark reports.
* Use matched inputs, the same transport, profile, host and concurrency, fresh private state per arm and deliberate warm-up. Alternate order, retain raw values and report paired differences and ranges. Repeat with a second scale or workload family before generalizing. Keep affected small and common cases alongside stress cases.
* Land reversible changes on linear main. Keep fixture-first regression work, cross-layer specifications, independent verification and native qualification under [repository rules](../AGENTS.md). Preserve the architecture DAG, corpus ratchet of 1.000, zero untyped error matches and CLI, schema, MCP, storage and documentation parity. Run focused controls, formatting, Clippy and the Cronet suite. Qualify the default transport and every affected platform before claiming portable gains.
* For each decision append the revision pair, workload, raw result location, work counts, timing and memory deltas, behavioral checks, trade-off and verdict here. Reassess the remaining work after each change. An extra pass already removed by an earlier wave cannot be counted twice.

Opening checks on macOS passed formatting, Clippy with warnings denied, and the locked offline Cronet suite with 2,016 passed and 16 ignored. The corpus ratchet was 241/241. The next decision is whether W3 can preserve exact numeric search with one retained tree. No optimization or dependency replacement has yet been accepted.
