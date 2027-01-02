# 93 — Runtime optimization from acquisition to answer

1 January 2027 · Opening audit of [`b8f85ea`](https://github.com/MeSH-Inc/pleb/tree/b8f85ea4d13e6ff1c79eeac934dc68fa735d0850) · Implementation results for W3, W4 and W7

**Minimize the work, memory and time required to deliver a correct, complete and trustworthy answer to the agent.** Follow the request from the outside in to discover unnecessary work. Decide which layer should own each operation, implement from the bottom up, then measure the entire request again.

**Results so far.** [JSON search](#w3--structured-data-and-number-identity) over 8,192 rows with one exponent saves 6.45 MiB of peak memory at the paired median. [HTML discovery](#w4--html-classification-and-text-selection) skips unused hints and reuses eligible source trees. [Capped PDF evidence capture](#pdf-evidence-with-a-display-cap) starts one worker and saves a median 5.65 ms on a two-page document and 7.93 ms on 128 pages. [Grouped search reads](#grouped-search-reads) parse a shared page once. On a large page this saves a median 5.04 ms for four found anchors and 16.06 ms when two of the four are missing. [Saved HTML evidence](#html-evidence-with-a-find-miss) no longer parses the page again after a find miss, with no measurable change in latency.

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

**Why JSON went first.** Replace zero, one or 8,191 occurrences of `10000` with the equal-length spelling `1.0e4`. Keep the final row and the query `ravenwood` fixed. Within each round, subtract integer from one-exponent find. The median differences were +6.09 MiB (range +5.94 to +6.09), +1.61 ms CPU and +2.06 ms wall (range +0.92 to +2.75). The one-exponent case must report an extra distinct spelling. `--fields 8191.relay` bypasses the rewrite and returns identical text across inputs. This isolates a promising branch for measurement. Its full observed difference includes other work such as aggregation. Only a same-input implementation comparison can establish savings.

**Where the evidence is weaker.** The guides contain 1,024 paragraphs with the only match in the appendix. All three find-only routes delivered identical text and both HTTP routes made one GET each. Adding a section to HTML find changed wall time by a paired median +0.19 ms with a range of −1.19 to +1.17 ms. That case delivers more text. Both comparisons include different output work. They cannot tell us the cost of an individual parse. Use pass counters first.

**Shared daemon control.** The separate [overlap test](../bench/soak_daemon_mcp.py#L176) completed 500 CLI fetches and 125 MCP sessions in 125 overlapping rounds. Daemon RSS rose from 16,752 to 17,088 KiB, all three descriptor samples were 13, requests matched exactly and shutdown left no children or socket. This three-second run checks overlap and cleanup. It cannot establish long-term growth, sustained throughput or tail latency.

This opening pass traced production paths across the repository. Only the workloads above were timed in the opening pass. No live providers, external sites, native browser runs, Linux execution or release-profile comparisons are represented in these numbers. Source findings below describe operations and conditions at the pinned revision. Later measurements are recorded under their respective waves.

### Comparing two revisions

Save each release binary outside the checkout after building the corresponding revision with the command above. Run the current probe from the repository root. Each invocation warms every case on each binary once, then records six pairs with alternating order and separate private state for each arm. A pair must deliver identical stdout and the expected number of requests before its timings can be recorded. The JSON and HTTP CSV files combine two invocations per suite with a leading run number.

```sh
python3 -B bench/runtime_probe.py "$w3" --against "$opening" --suite json
python3 -B bench/runtime_probe.py "$w4" --against "$w3" --suite http
```

All paired measurements use the same macOS host, release profile and Cronet feature as W0. The JSON and HTTP cases use warm filesystem state and a fresh CLI process for each request. The PDF capture study uses a [release test executable](#pdf-evidence-with-a-display-cap) to reach the operation with a loopback fixture. The ranges describe observed samples. These runs do not estimate production tail latency, daemon throughput or cross-platform gains.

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
| `serde_json`, `serde`, `schemars` | Retain the Serde parser. W3 removed the extra tree and kept lexical and schema parity. The [previous parser study](42-extract-parser-consolidation.md) found that number representation choices can change spelling. |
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
| W3 | Accepted a single typed projection with borrowed number spellings. | W0 JSON controls |
| W4 | Accepted bounded hint reuse. Section and find selection remains open. | W0 guide controls |
| W5 | Can transport and browser owners deliver completed work earlier? | W1 resource and identity checks |
| W6 | Can a solo fetch skip producing a follower payload? | W2 generation rules and W5 ownership |
| W7 | Accepted one worker per canonical PDF capture with a display cap. Accepted one HTML parse per grouped search read. Accepted one parse fewer for a find miss in saved HTML. | W3–W6 where relevant |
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

**Accepted in [8bb9dd6](https://github.com/MeSH-Inc/pleb/commit/8bb9dd690006db4d731e128350823a4f45b5b66d).** Keep the original number spelling on the value that owns it. The [projection visitor](../src/extract/json.rs) borrows unescaped keys, strings and exceptional number tokens from the input. Serde still checks syntax, number range, depth, escapes and trailing data. On find and eligible numeric focus a forward cursor locates the next number for each numeric callback, before object sorting or duplicate key replacement. The cursor can read the full source once. It never creates a rewritten document.

[JSON](../src/extract/data.rs#L2382) and [NDJSON](../src/extract/data.rs#L3188) now distinguish a number from a quoted lookalike directly, including inside arrays and nested fields. Hoisting needs only this tree. The [OpenAPI renderer](../src/extract/openapi.rs) shares it with [YAML](../src/extract/yaml.rs). Only numeric schema literals that need normalized display can reparse a single borrowed token. Field projection retains its direct Serde route. Full-source output retains its bounded raw writer. The reserved raw-value envelope delegates validation of its embedded JSON to Serde.

**Work removed.** Temporary counters around the original parse and rewrite calls showed that one exponent in the 8,192-row case created 286,726 rewritten bytes and a second full tree. With 8,191 exponents the rewrite was 303,106 bytes. Both now need one projection parse, one tree and zero rewritten bytes. The integer and field controls already needed one parse. The [regression tests](../src/extract/data_tests.rs) exercise source borrowing, typed hoisting, literal search, focus, escaped and repeated keys, invalid numbers, embedded JSON and version detection. A separate differential run compared 334 CLI JSON responses, excluding only elapsed time, with zero differences.

**Paired release results.** The [156 recorded pairs](93-runtime-json.csv) compare the opening binary at `d711dd6` with `8bb9dd6`, build ID `72aacac6f21b81d2`, SHA-256 `d619deb3995e7041f73a262d0d09b387684e66ef53b11f69d0bfa3e1b4e7d732`. The two commits before this change share the same production sources. Each row below gives the median of the twelve candidate-minus-baseline differences. Brackets show the minimum and maximum paired wall-time differences. Each pair had identical stdout and request counts.

| Workload | Wall ms [range] | CPU ms | Peak MiB |
|---|---:|---:|---:|
| 8 rows, one exponent | +0.29 [−2.19, +2.17] | +0.01 | −0.04 |
| 8,192 rows, integers | −0.42 [−2.02, +0.72] | −0.53 | −0.47 |
| 8,192 rows, one exponent | −2.10 [−3.06, −0.43] | −2.02 | −6.45 |
| 8,192 rows, 8,191 exponents | −1.88 [−2.84, −0.58] | −1.92 | −6.60 |
| 8,192 rows, search for `1.0e4` | −2.03 [−2.83, −0.99] | −1.90 | −6.45 |
| 8,192 rows, one exponent, `--fields` | +0.10 [−1.10, +0.91] | +0.10 | +0.04 |
| 119,000 rows, one exponent | −30.58 [−36.23, −28.06] | −30.74 | −92.38 |
| 119,000 rows, 118,999 exponents | −32.45 [−37.00, −30.62] | −32.15 | −94.43 |
| 16,384 OpenAPI paths | −2.07 [−3.20, −0.58] | −1.78 | −2.30 |
| NDJSON numeric focus | +0.01 [−1.59, +1.06] | −0.03 | +0.02 |
| Certified miss on complete small table | +0.06 [−0.75, +0.88] | −0.10 | +0.02 |

The sparse near-limit input is 4,165,004 bytes. Median peak memory fell from 187.29 to 94.91 MiB. The 8,192-row sparse case fell from 22.66 to 16.21 MiB. Large JSON wins persisted across both runs. Small cases, NDJSON and field controls have mixed timing results. A clipped table correctly declines to certify a miss, so the absence control uses the complete small table.

### W4 — HTML, classification and text selection

**Accepted hint discovery in [ff65154](https://github.com/MeSH-Inc/pleb/commit/ff651541aaf0b14c3acc4b1b8de7f815f4fd8fbc).** [Fetch](../src/fetch/mod.rs#L1598) distinguishes ordinary output, navigation with hints, and navigation with both links and hints. An ordinary request needs discovery only if its anonymous, complete HTTP 200 HTML can reach the [passive cache](../src/fetch/mod.rs#L3824). This excludes `--no-cache`, authenticated requests and ineligible destinations. Navigation can consume hints immediately with caching disabled. The fetch still decodes the body for extraction, including the acquired charset and lossiness information.

[Detection](../src/docs_index/mod.rs#L402) inspects at most the first 128 KiB, stopping before a split UTF-8 character. For a short page, reuse the unchanged classification tree or [inspect the newly parsed source](../src/extract/dom/mod.rs#L200) before shadow DOM or React rewrites. A previously rewritten tree, a browser tree built before BOM removal or a document longer than the cap still needs a separate bounded parse when hints are requested. A full document can cause different HTML parser recovery within its prefix.

[Parser counters](../src/fetch/tests.rs#L3670) measure calls during the live projection, after any classification work. The original path ran discovery regardless of the destination of the result.

| Projection input | Before | After |
|---|---:|---:|
| Short page from bytes, passive hints or navigation | 2 | 1 |
| Short page with unchanged classification tree, hints requested | 1 | 0 |
| Already classified, no consumer, short or long | 1 | 0 |
| Already classified, hints requested, long or rewritten | 1 | 1 |
| Already classified, authenticated | 0 | 0 |

[Boundary tests](../src/docs_index/mod.rs#L1361) compare exact format, root, URL and order with the standalone detector, including malformed markup. The [redirect test](../tests/wave3_docs_index.rs#L1033) checks navigation with and without links, cache reads and passive writes. The baseline and candidate map requests produced the same result and contacted the same six paths once each, including one documentation index request. The cache-disabled run persisted no hints.

**Paired release results.** The [60 recorded pairs](93-runtime-http.csv) compare W3 with W4 alone, build ID `e4a29dab1626a0e4`, SHA-256 `77af35dcde70a945c233886614eae267a465bda4c178ecc4fac76aac40f2b766`. These are direct, cache-disabled Cronet CLI requests to a loopback origin. Every arm made one GET. Each pair produced identical stdout. The following are paired median differences with the observed wall-time range.

| Workload | Wall µs [range] | CPU µs | Peak KiB |
|---|---:|---:|---:|
| Raw guide, bypasses projection | +220.5 [−1,267, +926] | +402 | +152 |
| Find on 111,656-byte guide | −408.5 [−10,039, +676] | −459 | −16 |
| Same guide with Sphinx hints | −99 [−2,087, +754] | −265 | −24 |
| Find on 158,851-byte guide with hints | −937.5 [−1,559, −347] | −967 | +192 |
| Find on small page with hints | −2.5 [−932, +1,125] | −175.5 | +48 |

The long guide improved in every pair. Shorter cases and the raw control varied in both directions. The parser counts justify removing the unused work. The timings support a latency improvement for the long guide only. These runs do not measure a warm page-cache hit or a map speedup.

**Still open — section plus find.** [Finalization](../src/extract/mod.rs#L2706) first extracts uncapped sections, searches the whole document and can call [section extraction](../src/extract/focus.rs#L589) again when the lead exceeds the remaining cap. Both calls split and materialize the union. Try retaining selection ranges and emitting once after the match budget is known. Compare short and oversized sections, missing selectors, repeated headings, UTF-8, fences, PDF page context and authenticated redaction. Preserve match counts, offsets and completeness. The opening section comparison had mixed timings. Count work before changing selection. The [find path](../src/extract/find.rs#L1230) already shares folded data. Profile 1 versus 16 phrases before replacing its matching algorithm.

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

#### Grouped search reads

[Search reads](../src/search/read.rs#L220) group hits that differ only in their fragment and acquire the page once. A group also handles a lone anchored hit, because a missing anchor falls back to a focused read. At 7e646ab the group had its own copy of the live projection. The copy discarded the tree from classification, then decoded, parsed and rendered the page for every member and again for every missing anchor.

**Correctness first.** Comparing each member with a separate fetch of its URL found two faults in released versions. Every member after the first reported the first member's fragment in `final_url`. Reads from a Markdown mirror lost the title, author and date of the page. Commit f8c2648 removes the copy, so both paths use the [same page projection](../src/fetch/mod.rs). The [comparison](../tests/wave1_fragment_window.rs) covers HTML, mirrors, native Markdown, a legacy charset, JSON and redirects with and without a fragment.

**Shared work.** A group now decodes once and [keeps one tree](../src/fetch/mod.rs). Members before the last render from a copy, since pruning changes the tree. A draft rendered without placing an anchor is the same for any selection, so a missing anchor finishes that draft with its focus and does not render again. Feeds, structured data and API summaries depend on the selection and keep their separate drafts.

| Hits on one page | HTML parses before → after | Renders before → after |
|---|---:|---:|
| One, anchor found | 2 → 1 | 1 → 1 |
| One, anchor missing | 3 → 1 | 2 → 1 |
| Two, found | 3 → 1 | 2 → 2 |
| Four, found | 5 → 1 | 4 → 4 |
| Four, two missing | 7 → 1 | 6 → 4 |
| One explicit focus, control | 1 → 1 | 1 → 1 |

Parses include classification. An anchor within a paragraph is found but gets no position, so its fallback still renders again, and parses again if it is the last member. The [count test](../src/fetch/tests.rs) covers that case and compares every member with a separate projection.

**Paired cost.** The [probe](../bench/runtime_probe.py) runs the real search read against a loopback page of eight sections, with one GET per read. The [raw rows](93-runtime-grouped.csv) hold three runs of six measured rounds, so 18 pairs per case. Values are medians and the median of paired differences, with the full range in brackets. The page has 128 paragraphs per section unless noted.

| Hits on one page | Read ms before → after | Paired read ms | Paired CPU ms | Paired peak MiB |
|---|---:|---:|---:|---:|
| One explicit focus, control | 23.43 → 23.50 | +1.67 [−5.05, +16.29] | −0.19 [−1.59, +1.52] | +0.20 [−0.73, +0.58] |
| One, found | 12.40 → 11.13 | −1.31 [−4.48, +1.30] | −1.22 [−5.98, +0.46] | −0.17 [−0.86, +0.75] |
| One, missing | 27.64 → 20.63 | −7.18 [−12.05, −4.96] | −6.80 [−12.13, −4.68] | −0.36 [−0.92, +0.44] |
| Two, found | 19.39 → 16.64 | −2.62 [−6.29, −0.67] | −2.72 [−4.94, −0.86] | +0.71 [−0.31, +1.56] |
| Four, found | 32.56 → 27.58 | −5.04 [−7.31, −4.00] | −5.18 [−7.98, −3.14] | +0.63 [−0.36, +1.28] |
| Four, two missing | 63.05 → 46.59 | −16.06 [−28.26, −14.76] | −16.21 [−23.60, −14.51] | +0.50 [−0.67, +1.31] |
| One, found, two paragraphs | 3.66 → 3.67 | −0.03 [−1.12, +1.75] | −0.25 [−2.58, +1.69] | +0.11 [−0.05, +0.22] |
| Four, two missing, two paragraphs | 5.01 → 4.64 | −0.53 [−2.88, +0.83] | −0.54 [−2.65, +1.71] | +0.16 [−0.03, +0.38] |

Accepted. Large pages with a missing anchor or several hits are faster in all 18 pairs. Keeping a second tree costs a median 0.5–0.7 MiB of peak memory. One found anchor is faster only at the median, and a small page shows no difference that stands out from noise. The control does not use the changed path. Its read time varied most, while its CPU time held steady. The host was shared, with a one-minute load of 7 on 12 cores when each run started.

The baseline is the source of 7e646ab and the candidate that of 4e1c81c, both with the same probe. Executable SHA-256 prefixes are `0c62dcaa1b0536c6` and `ce61d8f4d6e6908d`. Parse counts come from a temporary counter on the baseline and the count test on the candidate. Render counts come from reading the code. Delivered content, truncation, offsets and warnings matched in all 144 pairs. Each found anchor still costs a render. Placing several anchors in one render is untried.

#### HTML evidence with a find miss

A page with a large script payload may still add text in a browser, so its static HTML cannot certify that a term is absent. An ordinary fetch reads this from the tree it then renders. The [saved evidence path](../src/fetch/mod.rs) parsed the page again after a miss to ask the same question.

**Accepted.** The [projection](../src/fetch/representation.rs) now reports the payload from its own tree, before rendering uses it up. It decodes the same bytes with the same declared type, so the answer is the same. Only a body without a declared type that is not HTML differs. It is no longer parsed as HTML to look for a payload. A [unit test](../src/fetch/representation.rs) compares the report with a separate parse and checks that the projection parses once. The [evidence test](../tests/evidence_tests.rs) covers a miss, a partial miss and a hit on a page with a payload, and a miss on a page without one.

| Saved page and search | HTML parses before → after | Capture Δ ms [range] | Faster pairs | CPU Δ ms |
|---|---:|---:|---:|---:|
| 1,024 paragraphs, no search | 2 → 2 | +1.16 [−4.69, +11.16] | 11/24 | −0.24 |
| 1,024 paragraphs, found | 3 → 3 | −2.55 [−11.74, +6.49] | 13/24 | −0.26 |
| 1,024 paragraphs, missing | 4 → 3 | −1.87 [−22.56, +9.43] | 13/24 | −2.05 |
| 1,024 paragraphs, one of two missing | 4 → 3 | −2.97 [−20.67, +6.21] | 18/24 | −3.79 |
| 1,024 paragraphs, large payload, missing | 4 → 3 | −0.53 [−10.40, +9.18] | 14/24 | −0.38 |
| 16 paragraphs, missing | 4 → 3 | +0.03 [−14.44, +17.36] | 12/24 | +0.07 |

The latency result is inconclusive. A capture takes 57–77 ms, and the controls vary as much as the changed cases. The change is accepted because it deletes a pass and its code at no cost in memory or output. The [144 pairs](93-runtime-html-evidence.csv) from four runs matched on displayed text, search result and archived projection. Parse counts come from a temporary counter in both versions. Executable SHA-256 prefixes are `24e3d9466adb2767` and `a0289ce3ac19e279`.

**Three parses remain.** Classification on arrival, the archived projection and the displayed projection each parse the page. The archived one must stay a function of the stored bytes alone, because citations replay it offline. The displayed one could render from a copy of the archived tree. That would hold a second tree during the durable commit to save about as much as this change did, so it is not pursued.

#### PDF evidence with a display cap

[Saving evidence](../src/evidence/ops.rs#L318) first commits a verified canonical projection. At [39612cb](https://github.com/MeSH-Inc/pleb/commit/39612cb8469db4fa85413df3036c726cc61546e7) any display cap caused another [worker dispatch](../src/fetch/representation.rs#L496), even when the full text fit. Both workers received the same [format, page limit, text limit and Unicode policy](../src/extract/pdf/mod.rs#L290). Only the parent used the display cap.

**Accepted in [b7c7287](https://github.com/MeSH-Inc/pleb/commit/b7c7287e20c53f151b5c0948ad9cd287a6d0f7e2).** The [reuse check](../src/fetch/mod.rs#L1854) allows a display cap on an otherwise canonical Markdown body. Acquisition and projection must both report a complete outcome, and the recipe and unit boundaries must both identify a PDF. A complete outcome can still carry source warnings or omitted pages. Different scopes, formats, reveal policies, selections, offsets and fragments retain their existing path. [Offline replay](../src/fetch/representation.rs#L463) still rejects display limits.

After commit, the [display path](../src/extract/pdf/mod.rs#L547) moves the same document into the response. If the text exceeds the cap, the existing Markdown slicer accounts for continuation space, fences and source offsets. The display recomputes table advice for the visible range and preserves the source warning, completeness flags, full text digest, headings and section summary. The archive keeps the full projection, page ranges and form-field ranges.

**Measurement.** The [capture probe](../scripts/architecture-runtime/pdf_capture.rs#L14) invokes the same operation as [`fetch --save-evidence`](../src/main.rs#L1216) with a pinned PDF from a loopback origin and an initialized private collection. Public-host restrictions are relaxed only by the test runtime. In each warm-up, a wrapper logs the PID and immediately executes the real supervised worker. Timed calls run the worker directly. Both release test executables use the same worker binary at the Cargo target path, build ID `521659fb40173f0e`. The worker protocol, extraction limits, sandbox and supervision are unchanged.

The [120 pairs](93-runtime-pdf.csv) combine four macOS runs of six alternating pairs per workload. Each call made one robots request and one PDF request. The arms matched on source, projection, unit index and displayed content hashes, byte counts, truncation, warnings and continuation offset. The 96-byte windows both resumed at byte 79. The saved projections were 151 and 7,859 bytes. Each run verified the stored snapshot and read the last page by citation after timing.

| PDF and display | Starts before → after | Capture Δ ms [range] | Faster pairs | CPU Δ ms | Parent RSS Δ KiB |
|---|---:|---:|---:|---:|---:|
| 2 pages, 96 B | 2 → 1 | −5.65 [−11.63, +9.82] | 23/24 | −4.90 | +24 |
| 128 pages, 96 B | 2 → 1 | −7.93 [−20.10, +1.95] | 23/24 | −5.97 | +32 |
| 2 pages, 1 MiB, fits | 2 → 1 | −6.46 [−15.56, +18.13] | 19/24 | −5.63 | +48 |
| 2 pages, uncapped | 1 → 1 | +0.03 [−10.08, +13.87] | 12/24 | +0.19 | +48 |
| 2 pages, text, 96 B | 2 → 2 | +0.48 [−9.42, +9.76] | 12/24 | +0.13 | +96 |

Deltas are paired medians, candidate minus baseline. Capture covers policy checks, acquisition, projection, durable commit and response construction with the default history setting. It excludes CLI formatting, setup and subsequent archive verification. CPU covers the whole test process and its reaped workers, including setup and verification. RSS is the test process high-water mark alone. Starts in the CSV repeat the separate count from each run's warm-up. For otherwise canonical Markdown, both binding and nonbinding caps saved a worker and reduced median CPU and latency in every run. Latency varied in both directions for the controls. These measurements cannot establish total memory savings or live network latency.

To reproduce, build [`runtime_study`](../tests/runtime_study.rs) at `39612cb` and `b7c7287` in the same target directory. Copy the reported test executable somewhere outside that directory after each build. Use the baseline as `$before` and the candidate as `$after`. Build the candidate last and leave its `pleb` executable in place for both arms. Each probe invocation produces 30 rows. The combined CSV adds a leading run number.

```sh
~/.local/bin/cargo test --release --locked --features cronet --test runtime_study --no-run
python3 -B bench/runtime_probe.py "$after" --against "$before" --suite pdf-capture
```

The [worker count test](../tests/runtime_study.rs#L36) covers binding and nonbinding caps, uncapped captures, text, full scope, changed reveal and find. [Fresh extraction comparisons](../src/extract/pdf/mod.rs#L1716) cover worker truncation, partial layouts, concealed text, table advice, UTF-8 boundaries and tiny caps. [End-to-end coverage](../tests/evidence_tests.rs#L4279) checks page and tail citations, digest failure before launch, a retained history receipt after display failure, [cancellation and retry](../tests/evidence_tests.rs#L4438) through [kill and reap](../src/extract/pdf/mod.rs#L430).

### W8 — Map, evidence and search

| Path and structural finding | Smallest experiment and acceptance test |
|---|---|
| [Map](../src/crawl.rs#L1822) asks for [all page URLs](../src/docs_index/mod.rs#L135). Each backend clones the entire list before a nonfocused consumer can break. | Visit borrowed URLs and allocate only accepted results. Use limits 1, 5 and all with duplicate and out-of-path entries. Preserve format disclosure, ordering, seed interplay and final truncation. Retain the [existing ordered crawl and batch scheduler](75-runtime-studies.md#ordered-crawl-and-batch-scheduling-in-production). |
| [Structured citation reads](../src/evidence/ops.rs#L1041) load a [verified projection and index](../src/evidence/store.rs#L1613), then [hash and validate again](../src/extract/structure_view.rs#L183). Each successful [validation](../src/extract/structure.rs#L324) encodes the index for its size, and [digest](../src/extract/structure.rs#L215) encodes it again. | Count three index encodings on an intact structured document read. Try one bounded counting and hashing writer and keep the verification result tied to that exact projection and index. Reject substituted indexes, altered cells, sliced citations and oversized records. Retain validation at every untrusted boundary. |
| [Evidence ranking](../src/evidence/search.rs#L215) discards inline excerpts at matching unit 129. With snippets, N scanned snapshots and W distinct winning snapshots can require N + W verified reads [under the collection lock](../src/evidence/search.rs#L96). | Compare 127, 128, 129 and dense matches with clustered and dispersed winners. Retain bounded excerpts for early candidates and reread only missing winners if it reduces verified bytes and lock time within the memory cap. Keep the [reference BM25 and citation checks](../src/evidence/tests.rs#L1433), corruption and no-snippet controls. Update the [exact reread assertion](../src/evidence/tests.rs#L1592) to expect one read per distinct snapshot with an uncached winning excerpt after the initial scan, and none for fully covered winners. |
| [Auto site search](../src/search/mod.rs#L1788) takes a [fingerprint](../src/docs_index/mod.rs#L1201) via a full cache lookup before checking the search result. A result miss with a stable fresh index can [read it again](../src/docs_index/mod.rs#L817) before checking the parsed cache. Each [decode](../src/policy/page_cache.rs#L1488) verifies trailer and body. | Target two full verified reads down to one for this case. Carry the verified observation within the request, rechecking revision, generation, freshness and authority. Count reads on result hits, misses, stale entries and parsed hits. Race replacement and clear. Keep zero cold probes, proxy isolation, robots policy and verified public egress. |
| All four index backends sort then truncate. [MkDocs](../src/docs_index/mkdocs.rs#L246) even builds every matching excerpt first. [The caller](../src/docs_index/mod.rs#L1336) overfetches before path filtering. | Start with delaying snippets and String clones until selection in MkDocs. Then compare bounded ranking across formats using the existing score, URL and stable tie order. Preserve deduplication, exact symbol matches, path-prefix semantics, cancellation and [site-index tests](../tests/wave3_docs_index.rs). |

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

Opening checks on macOS passed formatting, Clippy with warnings denied, and the locked offline Cronet suite with 2,016 passed and 16 ignored. The corpus ratchet was 241/241. W3 and the HTML discovery portion of W4 are now implemented. They keep the dependency versions, feature set, release profile and public contracts unchanged.

**W3 and W4 checks.** The completed release CLI matched all 96 opening-suite stdout hashes, byte counts and GET counts. Separate runs of `extract --json --max-bytes 2048` on all 236 fixture bodies with their declared MIME types and effective URLs matched the original responses after removing elapsed time. The final release also matched the 334 structured-data differential cases. The stripped Cronet executable grew from 21,717,312 to 21,733,856 bytes (+16,544 bytes).

The macOS suites passed 2,023 tests with Cronet and 2,012 with the default transport. Each ignored 16 opt-in cases. The corpus ratchet reached 243/243, including the two new fixtures. The three-second local daemon check completed 524 CLI fetches and 131 MCP sessions in 131 overlapping rounds. Descriptor samples stayed at 13. The daemon exited with no live children or remaining socket. These checks establish parity and cleanup for the tested inputs only.

**W7 PDF checks.** Both macOS suites passed with 2,029 tests on Cronet and 2,018 on the default transport, each with 16 ignored. The corpus held at 243/243. A separate 256-page check matched delivery and archive hashes for all seven views, including the 15,795-byte full projection. The release CLI matched all 96 opening cases on stdout hash, byte count and GET count. The stripped Cronet executable grew from 21,733,856 to 21,733,872 bytes (+16 bytes).

**W7 grouped read checks.** Both macOS suites passed with 2,032 tests on Cronet and 2,021 on the default transport, each with 16 ignored. The corpus held at 243/243. The default suite also showed that redirects lost the requested fragment outside Cronet. Commit 4acfa5f makes the transport loops inherit it. A later fix covers redirects found while revalidating a stored page, and pages reused from the page cache, the session and daemon buffers and concurrent reads, which reported the fragment of the request that stored them. The release CLI matched all 96 opening cases on stdout hash, byte count and GET count. The stripped Cronet executable stayed at 21,733,872 bytes.

**W7 find miss checks.** Both macOS suites passed, with 2,015 tests on Cronet and 2,004 on the default transport, each with 16 ignored and 11 documentation tests besides. The corpus held at 243/243. These counts come from the test lists. The grouped read totals above were summed from printed results, which repeat those of tests that run in a subprocess, so they are slightly high. The release CLI matched all 96 opening cases on stdout hash, byte count and GET count. The stripped Cronet executable went from 21,733,872 to 21,733,840 bytes (-32 bytes).

**Warm extraction baseline.** The [per-fixture results](93-runtime-corpus.csv) come from three runs of the default-feature release benchmark at [673a3f4](https://github.com/MeSH-Inc/pleb/commit/673a3f453567a2e058f69cd43839897f3fd07a14). Reproduce with `~/.local/bin/cargo run --release --locked --example corpus_benchmark -- --json`. Each run checked 21 classification cases and timed 215 decoded documents with one warm-up and 50 extractions each. The three passes through the corpus averaged 9.331, 9.424 and 9.673 ms respectively. The [category table](../README-FULL.md#benchmarks) uses the middle run by throughput. The document mix changed since the earlier 49-fixture sample, so use the paired results above to judge speedups.

The [linked result rows fixture](../tests/corpus/frontier_article_linked_result_rows_kept.html) was the slowest in all three runs at 483–492 µs. Include it as a repeatable HTML extraction control. Its share of a fixture pass says little about its frequency in real traffic.
