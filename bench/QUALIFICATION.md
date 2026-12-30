# Qualifying an evaluation run

Each case records applicable hard checks in `tier0_observations`. A value of
`pass` or `fail` means the check produced a valid observation. Use `unknown`
for an attempted check without a usable result and `unattempted` for a check
that did not run. Omit a code only if that case is outside its population.
Every failed check also appears in `tier0_vetoes`. A veto in a legacy case
still fails the run. A legacy summary alone cannot certify a successful check.
All four `summary.tier0_checks` entries and every case-status count are required.

Use `python3 bench/scorecard.py --report-only REPORT...` for diagnostics.
The default CLI exits 1 for a veto or an incomplete qualification, 2 for
invalid evidence and 0 for a complete pass. Report mode allows an incomplete
result but preserves veto and validation errors.

Before a qualifying run, have a verifier review the required suites, arms,
case populations, eligibility and candidate provenance independently of the
results. Pin these in a JSON file using the `qualification_inventory` shape
shown by a diagnostic report. Use `--qualification-manifest FILE` on the
qualifying run. Each required suite maps each required pleb arm name to
its inventory. Compare the candidate binary and revision with the build
record and the expected cases with the frozen source fixtures. Do not
automatically copy the report under review into its own manifest.

The population digest covers sorted pairs of case ID and sorted eligible
veto codes. The conditions digest covers scorer version, split, tokenizer,
budgets, runtime options, observed features and custody class. Both digests
use `eval_contract.sha256_json`. Check the measured build ID and SHA-256 of
the executable bytes separately. The manifest must cover all four vetoes
for the same executable, build ID, working revision and feature set. Run a
separate qualification for each candidate or backend.
Missing arms, changed populations, stale reports, skipped
checks, unknowns and missing provenance keep qualification open. Individual
suite bounds are descriptive for synthetic or correlated panels. The sum
of counts across arms does not establish an independent sample size.

Keep sealed reports aggregate-only. They can contribute comparative metrics
without serving as case-level proof of a mandatory check. Live measurements
remain separate from hermetic regression checks.

## Offline identity and structure probes

`python3 -m bench.eval_e1.e1b_evidence_replay --pleb-bin PATH` imports two
editions of a single URL, then replays both the returned citation and its
snippet handle. The separately computed UTF-8 slice exercises offset handling.
Reference header checks stay outside binary verification counts.

`python3 -m bench.structural.run_e2 --pleb-bin PATH --out REPORT` runs the
balanced developer panel. Navigation requires a correct destination and
fragment after removing unsigned tracking parameters. Exact href fidelity,
signed integrity, tracking hygiene, chosen image and full responsive
metadata have separate scores. Failure to extract counts as missing content.

`python3 -m bench.structural.relationship_study --pleb-bin PATH --max-bytes 200 --out REPORT`
compares 18 synthetic cases with fixed readers. Repeat with 128, 1024,
1550 and 8192 bytes, using distinct output files. Each reader receives only
its own representation. Markdown and fill-down share the same bytes.
Source-assisted repetition pays for the expanded text. The rendered reader
uses only the public UTF-8 row text. The index reader pays for compact JSON.
The last two use the same CLI call, whose full wire cost is reported separately.
The evaluator checks quoted coordinates afterwards, including repeated values
and empty cells. Reports distinguish abstentions, unavailable observations,
invalid rows and incorrect answers. Add `--dev-panel-out ROW_REPORT` at 8192
bytes to check each developer table row and the total cost of repeated calls.
These cases measure representation and deterministic reading only.

`python3 -m bench.structural.frontier --pleb-bin PATH` reports supplementary
relationship probes outside the mandatory corpus. Compare the inherited,
authored blank and repeated-value outputs. A collision shows what the
Markdown alone cannot recover. Formula labels are independent of MathML
annotations. A conflicting annotation must not replace the displayed tree.
The runner emits diagnostic JSON even when a frontier case fails.

`python3 -m bench.eval_e7.twins_and_templates --pleb-bin PATH --split dev`
measures the binary on synthetic twins and repeated templates. Run the
separate synthetic `--split holdout` for aggregate-only results on other
families. `--reference-only` exercises the Python scorer and is excluded
from the extractor comparison. None of these synthetic panels establish
performance on a broad, independently collected web sample.

## Compare one-call table reads with matched token and byte limits

Use the local, hash-checked `o200k_base` cache described in the [research
protocol](../docs/45-meta-hillclimb-protocol.md). This supplemental
comparison refuses to run without it.

```sh
uv run --offline --no-project --with tiktoken==0.14.0 python -B -O \
  -m bench.structural.relationship_budgets --pleb-bin "$BIN" --out "$OUT/budgets.json"
```

Each of two URLs has nine synthetic editions. Every observation must match
the exact acquired digest. Each reader gets one reply at the same paired
limits. Report how many complete messages fit, how many answers are correct
and how many also identify the cell origin. A correct answer without room
for its full input earns no credit. Reuse the same observation at each cap
to separate delivery cost from timing variation. Directly clipped documents
are tested separately by `relationship_study`.

The `reader` column charges a serialized JSON string or index. The `wire`
column charges both CLI streams in JSON mode. The `plain` column charges
both streams from a separate plain CLI invocation and requires identical
body bytes, including an exact edition pin in the structured-row guidance.
Only JSON exposes the index. Source repetition is a modeled alternative.
Count its expanded bytes, preserve the original measured cost and distinguish
the projected wire from observations. The repeated trials, token limits and
counterfactuals do not create additional independent families.

## Release and soak controls

Run `python3 -O -m unittest bench.test_release_qualification` to check
known-good and deliberately broken status, response, schema, wire, identity
and growth cases without packaging a release. The tests execute the shipped
Python validation blocks with optimization enabled.

Run `bash scripts/soak-daemon-mcp.sh --pleb-bin PATH --duration-secs 60`
from a checkout. A loopback server holds one CLI request and one MCP request
until both reach it. Each successful round requires the correct body for
each caller, four distinct CLI responses, one MCP fetch and the initial
daemon PID. The peak RSS budget is 65,536 KiB over baseline by default.
Both the midpoint-to-end delta and the increase between the final two
quarter medians must fit the late-growth budget of 16,384 KiB. Override
these with `--max-rss-delta-kb` and `--max-sustained-rss-kb`. File descriptor
checks use `--max-fd-delta` on baseline, midpoint and final samples. All
peaks are sampled. A short run checks the harness and cannot establish
long-duration stability.

## Fixed-input witnesses

With an external `CARGO_TARGET_DIR` and isolated test state, refresh the
ignored, machine-local fuzz lock if needed, then use locked builds. The
target filter keeps metadata offline when other platforms are uncached.

```sh
~/.local/bin/cargo metadata --offline --manifest-path fuzz/Cargo.toml --format-version=1 --filter-platform "$(rustc -vV | awk '/^host:/{print $2}')" >/dev/null
~/.local/bin/cargo test --offline --locked --test corpus_fuzz
~/.local/bin/cargo build --offline --locked --manifest-path fuzz/Cargo.toml --bin fuzz_citation_and_cache --bin fuzz_feed_and_sitemap --bin fuzz_markdown_and_data
python3 -O -m bench.fuzz_witnesses --bin-dir "$CARGO_TARGET_DIR/debug" --out "$OUT/witnesses.json"
```

Each binary must report executing every specified seed exactly once and
exit successfully. The report records seed and binary digests, elapsed
time and child peak RSS where available. This checks deterministic examples
of merged cache state, truncated or skipped feed items, structured rows,
transcripts and YAML operations. Mutation and sanitizer coverage remain
unmeasured in this mode.

For a second pass matching the application dependencies, use a fresh
source copy without a fuzz lockfile. Start with `cp Cargo.lock fuzz/Cargo.lock`,
repeat the metadata command and compare both lockfiles by name, version
and checksum before building. Keep the original application set intact.
Check the host-filtered Cargo metadata to distinguish extra build tools
from dependencies for other targets. Use a separate external build
directory and report. Compare the ordered seed hashes and executed counts
across both passes.

## Paired search allocation

`python3 -O -m bench.search_allocation --pleb-bin "$BIN" --out "$OUT/allocation.json"`
compares two client policies on the same loopback provider and origins. Five
scenarios cover short sections, late exceptions, ambiguous headings,
misleading headings and a document beyond either allowance. Each scenario
has two topics and both provider orders. Each fresh arm receives one
search, two outlines capped at 240 bytes each and two digest-pinned section
reads. Uniform assigns 560 bytes per hit. Adaptive assigns 880 and 240
when one heading matches more query terms and needs more space, otherwise
560 each. Both have a separate 8,192-byte combined CLI response limit.

A fixed reader selects a complete claim and exception from a single
section. The scorer independently checks both facts and the source edition
digest. Failure rates include wrong editions and abstentions, with separate
coverage and conditional rates. Dispatch counts and credits must reconcile
with the fixture log and ledger. An identity, accounting or budget mismatch
invalidates the trial. The report includes per-case bytes, wall time, peak
memory where available and descriptive paired 95% bootstrap intervals
clustered by scenario. Five designed scenarios cannot establish population
dominance or the performance of human or model readers.

## Compact MCP guidance

`python3 -O -m bench.mcp_guidance --pleb-bin "$BIN" --out "$OUT/guidance.json"`
captures the actual `core` catalog with a short ID and a maximum-length
encoded ID. It applies the baseline and candidate descriptions to copies
of the observed schema and requires each complete response with LF to fit
strictly below 4,096 bytes. The checklist scores the presence of specific
terms beside the relevant advertised fields. Its results measure wording.
No human or model tool choices are observed.

The 12 separate action checks (counted independently of the 10 lexical rubric
cues) negotiate MCP 2025-06-18, exercise real compact fetches on loopback and
use the resulting digest and offset for follow-ups. They check literal
presence, certified absence, ranked focus, headings, section selection,
stale-digest rejection, byte-exact continuation, table row provenance,
feature-aware `render_cronet` transport reporting (requiring `cronet` when
`pleb status --json` reports `cronet_enabled: true`, including official Cronet
release packages, and accepting `http1` when `false`), invalid-selector
rejection, `render_cef_guidance` enum/description coverage, and
`limit_credit_hint` default/credit guidance. The command returns nonzero for
broken action checks. Public search network behavior stays unmeasured.

## Candidate offline diagnostics

From the checkout root, select an external `CARGO_TARGET_DIR` and set
`OUT` to a private directory for the current run. Use the following
commands for the Cronet candidate. Omit `--features cronet` for HTTP/1.
Keep the reports for the two builds separate.

```sh
python3 -B -S -O -m bench.corpus_controls --features cronet --out "$OUT/corpus.json"
python3 -B -S -O -m bench.offline_qualification --pleb-bin "$CARGO_TARGET_DIR/debug/pleb" --corpus-report "$OUT/corpus.json" --out-dir "$OUT/studies"
```

The first command invokes `~/.local/bin/cargo test --offline --locked`
with two jobs, isolated pleb state and five exact test names. It runs the
protected corpus, perturbation panel, structural inverse, AST typed-error
check and AST inverse. Cargo must name the expected test and CLI artifacts
for this checkout and feature set. The runner records the compiler version,
binary hashes, runtime build ID, fixture digest and observed counts. A
failing AST test cannot emit a zero-match result. V4 counts named checks
here. The 559 perturbations are one panel and all four acceptance policies
use those same inputs. The separate panel bounds are in `corpus.json`.

The second command takes an existing binary, runs the developer and
synthetic studies and writes a **new** directory. Omit `--corpus-report`
to run only the Python-driven diagnostics. Individual JSON reports retain
their measured populations and costs. `e8.json` is the diagnostic scorecard.
`summary.md` and `summary.json` separate quality failures from unknown and
inapplicable observations. Every pleb arm must match the binary hash, build
ID, observed features and checkout revision. The checkout revision records
where the harness ran. Verify build provenance separately for externally
compiled binaries. Each study runs without Python site packages, so optional
tokenizers cannot fetch assets. Estimates use the tokenizer label in each
report. Runner RSS covers the Python process. Navigation and other client
trials record CLI child RSS separately where available.

Exit zero means the diagnostic finished without a measured veto or compact
action error. Missing evidence still leaves the internal gate unknown.
A measured veto or action failure returns 1. Invalid evidence, an execution
failure without usable results, or mixed identities return 2. These public
fixtures do not supply live, sealed, OS backend, calibrated judge or
longitudinal observations. Use the independently reviewed manifest workflow
above for a qualification decision.

## Qualify a relocated Cronet package

Use a clean checkout with pinned native inputs, a primed dependency cache,
an external `CARGO_TARGET_DIR` and a new private output directory. Set `BIN`
to the absolute path of the relocated `bin/pleb` after the archive passes
`scripts/test-release.sh`. Keep `libcronet.so` beside the binary on Linux.

```sh
python3 -B -E -S -O -m bench.offline_qualification \
  --qualify-package --verify-os-egress --pleb-bin "$BIN" --out-dir "$OUT/qualification"
```

The runner builds release-profile Rust controls offline and reproduces the
production executable. For unsigned Linux and ad hoc macOS packages, it
compares the exact transformed bytes. For a Developer ID package, export
`PLEB_APPLE_TEAM_ID` with the expected signing team before running the command.
The verifier checks the Apple Developer ID Application signature, identifier,
team, hardened runtime and timestamp. It removes the signatures on two private
copies and compares the entire remaining payload. All studies run the original
signed binary and pin its full hash. Check the notary receipt separately with
`scripts/test-release.sh --require-notarized`.

`offline_inventory.py` enumerates 17 studies, 27 arms and 450 case observations
from the input fixtures. It pins a separately enumerated population, adds
three MathML false-certification checks and verifies a digest of the complete
static protocol. Review changed inputs and eligibility before updating either
pin. Outcomes have no role in constructing these digests.

Before the first study, `plan.json` binds the protocol to the Git tree,
revision, executable, observed features, platform probe, release build and
test executables. `manifest.json` is the scorecard input for the 22 active
pleb arms. The driver additionally checks the reference and four smoke arms,
including the identity oracle, mock reader, exact exclusions and independent
hard observations. It verifies the frozen files and artifacts again at close.
The 96 checks span 21 custody, 47 false-certification, 24 concealment and four
regression observations. These include dependent cases and repeated families.

`--verify-os-egress` measures a local fixture with the default transport,
without a proxy or daemon. A matching URL, digest, completion, one GET and
actual Cronet strategy are required. A separate proxy observation verifies
HTTP/1 only.

- On Linux, use a host with unprivileged user and network namespaces, `ip`,
  `nft`, IPv6 and a dummy interface. The private namespace must count loopback
  packets, no other packets during acquisition and four deliberate drops
  afterward across TCP, UDP and both address families.
- On macOS, `nettop` follows only the measured PID. Two short-lived IPv4 and
  IPv6 loopback sockets calibrate both the UDP and total payload counters
  before that process executes the package. `sandbox-exec` limits TCP to
  the fixture and UDP to port 443. A UDP route check can call `connect`
  without transferring a payload. Both observers must span process exit
  and agree on two final samples. Only the calibration datagrams and the
  independently counted HTTP exchange may contribute bytes. This measures
  per-process payload bytes. It cannot count empty datagrams or traffic by
  unrelated processes. See [Chromium's route check](https://raw.githubusercontent.com/chromium/chromium/154.0.8037.49/net/dns/host_resolver_manager.cc).

Omitting the option leaves a mandatory check unattempted. Package mode
exits 1 for any incomplete or failed gate and 2 for invalid input or
evidence. A zero exit covers the fixed offline protocol. Inspect `summary.md`
for utility misses and scope. Separately qualify CEF with its native NetLog
suite, upgrades, long-running behavior and the other release gates.

## Supplemental architecture checks

Run these checks from the checkout root. Use the relocated package as `BIN`.
For the upgrade tests, `RC17` and `AUDIT` are independently built default
CLIs from `c64af53` and `c9f8ba8` on the same target. Keep each executable
beside any library it needs.

```sh
python3 -B -E -S -O -m bench.architecture_probes --pleb-bin "$BIN"
python3 -B -E -S -O scripts/check-migration.py "$RC17" "$AUDIT" "$BIN"
for old in "$RC17" "$AUDIT"; do
  python3 -B -E -S -O -m bench.eval_e7.diff_stability --pleb-bin "$BIN" --baseline-bin "$old"
done
```

The first command crosses four protocol revisions, both tool profiles and
both routing modes. It tests 16 independent MCP sessions, including a
maximum-size ID, an oversized ID and recovery on the same connection.
It also runs 300 synthetic policy updates. The six conditions combine
one and four writers with zero, one or 512 reservations per provider.
All grants, accounts and holds must survive the updates. The full case
also exercises exact settlement. The reported time includes process
startup and durable writes. These trials make no provider requests.

The migration test replaces an executable during an MCP session and
checks interrupted and repeated upgrades. Keep the cross-version
diff comparisons separate from the same-binary stability panel.

### Offline public capture on Linux

Use Linux with unprivileged user and network namespaces, Python 3.12 or
later, util-linux and iproute2. To include the schema check, set `CLI_TESTS`
to the `cli_tests` test executable for this checkout and verify that the
debug CLI it invokes has the package's build ID. Run both the test and
the package with the same golden example.

```sh
unshare --user --map-root-user -- python3 -B -E -S -O -m bench.public_capture \
  --pleb-bin "$BIN" --schema-test "$CLI_TESTS"
```

The reader and origin start in separate, empty network namespaces.
A virtual Ethernet pair and a single host route present the origin
as a routed address. Neither side has a route to an external network.
The reader must store exactly one snapshot and refuse two identical
bodies with different response policies. Check the exit, error kind
and specific reason independently. The server must have received each
document request exactly once. After stopping the server, verify all
three archived quote ranges including the inherited cell. Omitting
`--schema-test` runs only the package checks.

### Native renderer observation

Run the [NetLog control](../tests/cef_protocol_tests.rs#L3695) with
`PLEB_RUN_LIVE_CEF=1` and `PLEB_CEF_RENDERER` pointing to the exact staged
renderer. Record its hash and protocol. On Linux, use the
[packet counter setup](eval_e6/egress_check.py#L508) in a fresh
`unshare --user --map-current-user --keep-caps --net` namespace so CEF
can start its own sandbox as the current user. After the loopback and
dummy routes and counters are installed, run the exact named test
instead of the Cronet request. Require at least one accepted TCP packet
to `127.0.0.1`, zero other packets and four subsequent calibration drops.

On macOS, start the renderer in its own process group with a private
cache and NetLog. Check readiness, the verified sandbox and `egress-v2`.
List the group members before and after the page request. For every
member, add a `-p PID` argument to both `nettop -n -x -P -L 6 -J bytes_in,bytes_out`
and its UDP-only variant using `-m udp`. Start them before writing the
fixture URL to the renderer. Check the returned DOM, HTTP status and
all network requests against the loopback origin. Record the exact
HTTP request and response lengths including the favicon, if any.
Require a zero baseline, unchanged membership at both checks, both
observers spanning renderer exit, monotone per-PID counters, and two
final totals equal to the HTTP exchange with zero UDP payload. This
measures the observed group during a single render. Receipts cannot
rule out a short-lived process absent at both membership checks.

### Independent PDF writers

With the optional packages already cached, compare the same
physical layouts in the E5 writer, ReportLab and PyMuPDF.

```sh
uv run --offline --no-project --no-config --with reportlab==4.5.1 --with pymupdf==2.3 \
  python -B -E -O -m bench.structural.pdf_breaks --pleb-bin "$BIN"
```

Compare focus and archived retrieval with literal find separately.
Check the archived projection and each snippet against the exact
UTF-8 slice. Keep wrapped compounds and inline hyphens as controls.
See the [recorded results](../docs/77-architecture-qualification.md).

## Scope of the architecture checks

Read the [architecture requirements](../docs/73-architecture-and-qualification.md)
alongside the reports below. A failed quality case stays in its denominator.
A measured hard violation fails the gate even if the rest of a panel passes.
If an applicable observation is missing, the gate stays open. Limits on
sample size or funding constrain inference about other workloads.

| Study | What the offline evidence measures | What needs separate evidence |
| --- | --- | --- |
| E1 | Citation bytes and returned handles across two editions, plus chosen URL, digest and local provider use under conflicting discovery results | Calibrated reader agreement, paid-provider economics and public routing. The fixed reader is a smoke control. |
| E2 | Link destinations, fragment errors, tracking removal, image choices and descriptors. Swapped table data, inherited cells and native and unsupported math have independent controls. | Broad document prevalence. Identical Markdown for an inherited cell and a blank establishes ambiguity for that projection only. |
| E3 | Equal literal access, digest-pinned navigation costs, coverage and query-specific absence certificates | Large independent recovery curves and reader abstention calibration |
| E4 | Loopback block reasons, exit codes, renderer starts and unsigned denial, with a separate second pass using the same state | Real network rescue, signing, escalation and cache-hit rates. The second pass can still miss cache. |
| E5 | Chosen representation and source digest, clean/full read and find costs, limit-specific omissions, PDF cell assignments and raw spellings | Broader layout and scan coverage. Keep joined-word retrieval success separate from raw PDF fidelity. |
| E6 | Synthetic concealed content, selected static wiring checks and an HTTP/1 proxy observation | Default Cronet requires that binary, actual backend and independent OS counters. CEF requires a separate renderer observation. |
| E7 | Synthetic retention and suppression, plus a controlled edit and preserved caveat in same-binary reextraction | Cross-version churn, adjudicated real templates and longitudinal recaptures |
| E8 | Eligible, attempted, evaluated and failed observations by veto, with per-panel confidence bounds | A reviewed candidate manifest, complete required observations and independent judge controls |

Run the following optimized controls separately from a candidate score.
They test both deliberately damaged observations and paired valid inputs.
Set `BIN` to the exact executable named `pleb` under test. The runner checks
that discovery by name selects that build and rejects skipped tests.
Count the named Rust corpus checks in their own report. Keep the unit test
count separate from the independent corpus trials.

```sh
python3 -B -E -S -O -m bench.contract_tests --pleb-bin "$BIN"
```
